#!/usr/bin/env python3
"""Validate raw benchmark/summary parity without interpreting performance claims."""
import hashlib
import json
import math
import os
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
errors = []

# #1429: the runtime binary's build inputs. A fresh velqu-runtime can only
# byte-match a capture when these are unchanged since the capture commit.
RUNTIME_INPUTS = ["crates", "Cargo.toml", "Cargo.lock", ".cargo"]

def git_run(root, *args):
    return subprocess.run(["git", *args], cwd=root, capture_output=True, text=True)

def runtime_input_drift(root, captured_commit):
    """True/False, or None when the diff is undecidable."""
    if len(captured_commit) != 40 or any(c not in "0123456789abcdef" for c in captured_commit):
        return None
    diff = subprocess.run(
        ["git", "diff", "--quiet", captured_commit, "HEAD", "--", *RUNTIME_INPUTS],
        cwd=root, capture_output=True)
    if diff.returncode == 0:
        return False
    if diff.returncode == 1:
        return True
    return None

def runtime_inputs_dirty(root):
    return bool(git_run(root, "status", "--porcelain", "--", *RUNTIME_INPUTS).stdout.strip())

def classify_target_mismatch(name, drift, dirty):
    """Decision for a local (non-CI) target/ artifact hash mismatch.

    Returns (kind, message): kind "note" for expected/undecidable states per
    ADR-0040, "error" for a decidable reproducibility failure.
    """
    if drift is None:
        return ("note", f"{name}: byte identity undecidable (capture commit unresolvable against HEAD); the capture-host gate applies at the capture commit")
    if dirty:
        return ("note", f"{name}: working tree has uncommitted changes under {', '.join(RUNTIME_INPUTS)}; byte identity is undecidable until the tree is committed or restored")
    if drift:
        return ("note", f"{name}: hash mismatch is expected staleness — runtime build inputs changed since the capture commit; refresh via scripts/benchmark + scripts/refresh-benchmark-manifest.py at the next evidence checkpoint")
    return ("error", f"manifest: hash mismatch for {name} with no runtime-input drift since the capture — reproducibility failure on this host (toolchain or flag divergence; docs/production/REBUILD.md)")

# This one capture predates the engine upgrade; never extend this exception to
# new manifests without retaining and validating their own captured artifacts.
HISTORICAL_PROOF_CAPTURE = "cf1490383fe5696e72a95165ee3ef8820e38d55e"
HISTORICAL_PROOF_SHA256 = "9ca122bd5e448c7cfd643dc96e4587db551fff84858fabb2b2037787bf1c2f28"


def artifact_hash_finding(root, name, artifact, captured_commit=""):
    """Check retained evidence strictly; label ignored generated outputs as historical.

    Git's normal check-ignore respects the index: a tracked file remains strict
    even if its pathname matches an ignore pattern. Missing files never pass.
    """
    rel = artifact.get("path", "")
    path = root / rel
    if not path.is_file():
        return ("error", f"manifest: missing artifact {name}: {rel}")
    expected = artifact.get("sha256")
    if expected == hashlib.sha256(path.read_bytes()).hexdigest():
        return ("ok", "")
    # verify regenerates this CLI output in place; other ignored paths are not
    # automatically evidence-free generated outputs and remain hash-strict.
    if (name == "proofPack" and rel == "examples/proof/dist/app.qpack"
            and captured_commit == HISTORICAL_PROOF_CAPTURE
            and expected == HISTORICAL_PROOF_SHA256):
        ignored = subprocess.run(["git", "check-ignore", "-q", "--", rel], cwd=root,
                                 capture_output=True)
        if ignored.returncode == 0:
            return ("note", f"{name}: historical capture hash differs from gitignored generated output {rel}; current bytes do not verify the historical artifact")
    return ("error", f"manifest: hash mismatch for {name}")

MANIFEST_V2 = "velqu-benchmark-manifest-v2"
MANIFEST_V3 = "velqu-benchmark-manifest-v3"
# v4 is the first format that *claims* runtime binding. The committed v3
# manifest (2026-12-02) predates harness recording in warm/cold, so v3
# cannot distinguish a historical capture from a new one; new captures
# therefore emit v4 with an explicit binding mode and are strict.
MANIFEST_V4 = "velqu-benchmark-manifest-v4"
BOUND_MODE = "runtime-bound"

def is_sha256(value):
    return (isinstance(value, str) and len(value) == 64
            and all(c in "0123456789abcdef" for c in value))

def binding_finding(manifest_format, recorded, manifest_runtime, summary_rel,
                    binding_mode=None):
    """Evidence-binding decision for one suite summary.

    recorded is the binaryHashes["target/release/velqu-runtime"] the summary
    self-recorded (None when absent). Returns (kind, message) with kind in
    "ok" / "note" / "error". v4 (explicit runtime-bound mode) requires a
    valid recorded digest matching the manifest for every suite; v2/v3 are
    legacy-unbound and report missing/malformed recordings as notes.
    """
    if manifest_format == MANIFEST_V4:
        if binding_mode != BOUND_MODE:
            return ("error", f"manifest: v4 manifest must declare binding.mode={BOUND_MODE!r} (got {binding_mode!r}); refusing to treat it as bound evidence")
        if not is_sha256(recorded):
            return ("error", f"manifest: {summary_rel} does not record a valid binaryHashes runtime digest (missing or malformed); runtime-bound v4 captures require it — recapture via scripts/benchmark")
        if not is_sha256(manifest_runtime):
            return ("error", "manifest: qRuntimeRelease sha256 is missing or malformed; runtime-bound v4 manifest cannot bind evidence")
        if recorded == manifest_runtime:
            return ("ok", "")
        return ("error", f"manifest: {summary_rel} records harness binary {recorded[:12]}... "
                f"but manifest qRuntimeRelease is {manifest_runtime[:12]}... — "
                "the manifest does not describe the binary that produced the evidence; recapture via scripts/benchmark required")
    if manifest_format not in (MANIFEST_V2, MANIFEST_V3):
        return ("error", f"manifest: unsupported format {manifest_format!r}; refusing to guess its binding semantics")
    if not is_sha256(recorded):
        # Historical evidence captured before the harness recorded
        # binaryHashes (committed warm/cold) cannot retroactively bind.
        # Label it unbound; only v4 captures claim binding.
        return ("note", f"manifest: {summary_rel} is legacy-unbound — no valid binaryHashes runtime digest recorded (historical pre-binding capture; next canonical capture emits runtime-bound v4)")
    if recorded == manifest_runtime:
        return ("ok", "")
    detail = (f"manifest: {summary_rel} records harness binary {recorded[:12]}... "
              f"but manifest qRuntimeRelease is {str(manifest_runtime)[:12]}... — "
              "the manifest does not describe the binary that produced the evidence")
    if manifest_format == MANIFEST_V3:
        return ("error", detail + "; recapture via scripts/benchmark required")
    return ("note", detail + " (legacy-unbound v2 manifest predates binding-integrity capture; the next canonical capture upgrades to runtime-bound v4)")

def load(rel):
    path = ROOT / rel
    if not path.is_file():
        errors.append(f"missing summary: {rel}")
        return None
    try:
        return json.loads(path.read_text())
    except Exception as exc:
        errors.append(f"invalid JSON {rel}: {exc}")
        return None

def read_raw_path(raw, summary_rel):
    raw_path = Path(raw)
    if not raw_path.is_absolute():
        raw_path = ROOT / raw_path
    if not raw_path.is_file():
        errors.append(f"{summary_rel}: raw path does not exist: {raw}")
        return []
    rows = []
    for line in raw_path.read_text().splitlines():
        if line.strip():
            try:
                rows.append(json.loads(line))
            except Exception as exc:
                errors.append(f"{summary_rel}: invalid raw JSONL row: {exc}")
    return rows

def raw_rows(summary, summary_rel):
    raw = summary.get("raw")
    if raw:
        return read_raw_path(raw, summary_rel)
    # Legacy cold summaries stored the same JSONL path on each result cell.
    paths = {r.get("raw") for r in summary.get("results", []) if r.get("raw")}
    if not paths:
        errors.append(f"{summary_rel}: missing raw path")
        return []
    rows = []
    for path in sorted(paths):
        rows.extend(read_raw_path(path, summary_rel))
    return rows

cold = load("benchmarks/raw/cold-start/summary.json")
if cold:
    rows = raw_rows(cold, "cold-start")
    expected = cold.get("samplesPer")
    cells = {(r.get("candidate"), r.get("class")) for r in rows}
    for cell in cells:
        count = sum(1 for r in rows if (r.get("candidate"), r.get("class")) == cell)
        if expected is not None and count != expected:
            errors.append(f"cold-start: {cell} has {count} raw rows, expected {expected}")
    for result in cold.get("results", []):
        cell = (result.get("candidate"), result.get("class"))
        count = sum(1 for r in rows if (r.get("candidate"), r.get("class")) == cell)
        if result.get("total", {}).get("n") != count:
            errors.append(f"cold-start: summary n mismatch for {cell}")

WARM_V3 = "velqu-warm-load-v3-randomized-repetitions"
WARM_V4 = "velqu-warm-load-v4-randomized-repetitions"
WARM_V5 = "velqu-warm-load-v5-latency-mean"
WARM_CANDIDATES = {"velqu", "raw-rust", "raw-bun", "elysia2", "lugas"}
WARM_ROUTES = {"C0", "C1", "C2", "C3"}
# v3 did not declare candidates, and both four- and five-candidate captures
# used the same format. Only the known pre-Lugas captures have the old matrix.
WARM_PRE_LUGAS_RUNS = {"g0-warm-1787214167", "warm-1789054920075"}

def measured_duration(value):
    return type(value) in (float, int) and math.isfinite(value) and value >= 0


def compatible_warm_percentiles(row):
    percentiles = (row["p50Us"], row["p95Us"], row["p99Us"])
    if not percentiles[0] <= percentiles[1] <= percentiles[2]:
        return False
    count = row["successfulRequests"]
    # JavaScript arrays cannot hold more than 2**32 - 1 entries.
    if count > 2**32 - 1:
        return False
    ranks = []
    for quantile in (0.5, 0.95, 0.99):
        scaled = quantile * (count - 1)
        whole = math.floor(scaled)
        ranks.append(whole + (scaled - whole >= 0.5))
    if any(ranks[i] == ranks[i + 1] and percentiles[i] != percentiles[i + 1] for i in range(2)):
        return False
    lower = [max(0, value - 0.05) for value in percentiles]
    # Each segment must reach its percentile's lower rounding bound.
    minimum_sum = ((ranks[1] - ranks[0]) * lower[0]
                   + (ranks[2] - ranks[1]) * lower[1]
                   + (count - ranks[2]) * lower[2])
    # A sequential IEEE-754 sum can accumulate error proportional to count.
    roundoff = count * 2**-53
    tolerance = max(1e-12, roundoff / (1 - roundoff))
    total = row["latencySumUs"]
    if total < minimum_sum and not math.isclose(total, minimum_sum, rel_tol=tolerance, abs_tol=1e-9):
        return False
    if ranks[2] == count - 1:
        upper = [value + 0.05 for value in percentiles]
        maximum_sum = ((ranks[0] + 1) * upper[0]
                       + (ranks[1] - ranks[0]) * upper[1]
                       + (ranks[2] - ranks[1]) * upper[2])
        if total > maximum_sum and not math.isclose(total, maximum_sum, rel_tol=tolerance, abs_tol=1e-9):
            return False
    return True


def validate_warm():
    before = len(errors)
    warm = load("benchmarks/raw/warm/summary.json")
    if len(errors) != before:
        return
    if not isinstance(warm, dict):
        errors.append("warm: summary must be a JSON object")
        return
    format_id = warm.get("format")
    if format_id not in (WARM_V3, WARM_V4, WARM_V5):
        errors.append(f"warm: unsupported format {format_id!r}")
        return

    raw = warm.get("raw")
    run_id = warm.get("runId")
    repetitions = warm.get("repetitions")
    levels = warm.get("concurrencyLevels")
    if not isinstance(raw, str) or not raw:
        errors.append("warm: missing or invalid raw path")
    if not isinstance(run_id, str) or not run_id:
        errors.append("warm: runId must be a nonempty string")
    if type(repetitions) is not int or repetitions < 5:
        errors.append("warm: repetitions must be an integer >= 5")
    if (not isinstance(levels, list) or not levels
            or any(type(level) is not int or level < 1 for level in levels)
            or len(set(levels)) != len(levels)):
        errors.append("warm: concurrencyLevels must list distinct positive integers")
    if warm.get("randomizedCandidateOrder") is not True:
        errors.append("warm: randomizedCandidateOrder is not true")

    candidates, routes = WARM_CANDIDATES, WARM_ROUTES
    if format_id in (WARM_V4, WARM_V5):
        duration = warm.get("durationSec")
        if type(duration) is not int or duration < 1:
            errors.append("warm: durationSec must be a positive integer")
        for field, expected in (("candidateIds", candidates), ("routeIds", routes)):
            declared = warm.get(field)
            if (not isinstance(declared, list) or len(declared) != len(expected)
                    or any(not isinstance(item, str) for item in declared)
                    or set(declared) != expected):
                errors.append(f"warm: {field} must list exactly {sorted(expected)} without duplicates")
    elif (isinstance(run_id, str) and run_id in WARM_PRE_LUGAS_RUNS
            and raw == f"benchmarks/raw/warm/{run_id}.jsonl"):
        candidates = candidates - {"lugas"}

    results = warm.get("results")
    if not isinstance(results, list):
        errors.append("warm: results must be an array")
    if len(errors) != before:
        return

    levels = set(levels)
    expected_count = len(candidates) * len(routes) * len(levels) * repetitions

    def index_cells(rows, source):
        by_cell = {}
        for i, row in enumerate(rows, 1):
            if not isinstance(row, dict):
                errors.append(f"warm: {source} row {i} must be a JSON object")
                continue
            candidate, route, concurrency, repetition = cell = (
                row.get("candidate"), row.get("routeId"), row.get("concurrency"), row.get("repetition"),
            )
            if (not isinstance(candidate, str) or candidate not in candidates
                    or not isinstance(route, str) or route not in routes
                    or type(concurrency) is not int or concurrency not in levels
                    or type(repetition) is not int or not 1 <= repetition <= repetitions):
                errors.append(f"warm: {source} row {i} has undeclared cell {cell!r}")
            elif cell in by_cell:
                errors.append(f"warm: {source} row {i} has duplicate cell {cell!r}")
            elif row.get("runId") != run_id:
                errors.append(f"warm: {source} row {i} runId does not match summary")
            elif format_id in (WARM_V4, WARM_V5) and (
                type(row.get("durationSec")) is not int or row["durationSec"] != duration
                or type(row.get("totalRequests")) is not int
                or type(row.get("errors")) is not int
                or not 0 <= row["errors"] < row["totalRequests"]
                or any(not measured_duration(row.get(key)) for key in ("rps", "p50Us", "p95Us", "p99Us"))
            ):
                errors.append(f"warm: {source} row {i} lacks a valid timed request measurement")
            elif format_id == WARM_V5 and (
                type(row.get("successfulRequests")) is not int
                or row["successfulRequests"] != row["totalRequests"] - row["errors"]
                or not measured_duration(row.get("latencySumUs"))
                or not measured_duration(row.get("meanUs"))
                or not math.isclose(row["meanUs"], row["latencySumUs"] / row["successfulRequests"],
                                    rel_tol=1e-12, abs_tol=1e-9)
                or not compatible_warm_percentiles(row)
            ):
                errors.append(f"warm: {source} row {i} lacks a valid mean latency measurement")
            else:
                by_cell[cell] = row
        # Every indexed cell belongs to the matrix and is unique, so cardinality
        # proves coverage without allocating the entire declared cross product.
        if len(by_cell) != expected_count:
            errors.append(f"warm: {source} missing {expected_count - len(by_cell)} of {expected_count} cells")
        return by_cell

    raw_cells = index_cells(read_raw_path(raw, "warm"), "raw")
    summary_cells = index_cells(results, "summary")
    for cell in sorted(raw_cells.keys() & summary_cells.keys()):
        if raw_cells[cell] != summary_cells[cell]:
            errors.append(f"warm: summary/raw mismatch for cell {cell!r}")

validate_warm()

profile = ROOT / "benchmarks/raw/profiles/startup-10000.json"
if not profile.is_file():
    errors.append("missing startup allocation/profile artifact")
else:
    try:
        profile_data = json.loads(profile.read_text())
        if profile_data.get("status") not in {"captured", "missing-artifact", "not-run"}:
            errors.append("startup profile has unknown status")
    except Exception as exc:
        errors.append(f"invalid startup profile JSON: {exc}")

route = load("benchmarks/raw/route-count/summary.json")
manifest = load(sys.argv[1] if len(sys.argv) == 2 else "benchmarks/manifest.json")
if manifest:
    try:
        head = subprocess.run(["git", "rev-parse", "HEAD"], cwd=ROOT, capture_output=True, text=True, check=True).stdout.strip()
        captured_commit = manifest.get("commit") or ""
        if len(captured_commit) != 40 or any(c not in "0123456789abcdef" for c in captured_commit):
            errors.append(f"manifest: capture commit is not a full git object ID: {captured_commit!r}")
        elif subprocess.run(["git", "merge-base", "--is-ancestor", captured_commit, head], cwd=ROOT, capture_output=True).returncode != 0:
            # Ancestry proves provenance only when it HOLDS (e.g. evidence
            # captured directly on an ancestor such as master). The delivery
            # flow squash-merges every packet and deletes its branch, so a
            # manifest captured on a packet branch is NEVER an ancestor of
            # post-merge HEAD — the pre-squash object may even linger locally
            # until gc. Non-ancestry is therefore the expected post-squash
            # state and is unprovable, not invalid (ADR-0040); PR review while
            # the capture ref lived is the compensating control.
            print(f"note: capture commit {captured_commit} is not an ancestor of HEAD {head} (squash-merged delivery); provenance enforced at PR review, per ADR-0040", file=sys.stderr)
        in_ci = os.environ.get("CI") == "true"
        drift = runtime_input_drift(ROOT, captured_commit)
        dirty = runtime_inputs_dirty(ROOT)
        for name, artifact in manifest.get("artifacts", {}).items():
            path = ROOT / artifact.get("path", "")
            if not path.is_file():
                errors.append(f"manifest: missing artifact {name}: {artifact.get('path')}")
                continue
            if artifact.get("sha256") == hashlib.sha256(path.read_bytes()).hexdigest():
                continue
            rel = artifact.get("path", "")
            if in_ci and rel.startswith("target/"):
                # target/ artifacts are host toolchain builds: byte identity
                # holds only on the capture host. CI verifies presence and
                # leaves byte identity to the capture host's canonical gate
                # (ADR-0040).
                print(f"note: CI: presence-only check for host-built artifact {name} ({rel}) per ADR-0040", file=sys.stderr)
                continue
            if rel.startswith("target/"):
                kind, message = classify_target_mismatch(name, drift, dirty)
                if kind == "note":
                    print(f"note: {message} (manifest captured {manifest.get('generatedAt', '?')} at {captured_commit[:12] or '?'})", file=sys.stderr)
                else:
                    errors.append(message)
                continue
            kind, message = artifact_hash_finding(ROOT, name, artifact, captured_commit)
            if kind == "note":
                print(f"note: {message}", file=sys.stderr)
            elif kind == "error":
                errors.append(message)

        # #1429 evidence binding: v4 runtime-bound manifests require every
        # suite summary to record a valid digest matching qRuntimeRelease.
        # v2/v3 are legacy-unbound: missing/malformed recordings are notes.
        manifest_runtime = (manifest.get("artifacts", {}).get("qRuntimeRelease") or {}).get("sha256") or ""
        binding = manifest.get("binding") if isinstance(manifest.get("binding"), dict) else {}
        bound_suites = ("benchmarks/raw/route-count/summary.json",
                        "benchmarks/raw/cold-start/summary.json",
                        "benchmarks/raw/warm/summary.json")
        if manifest.get("format") == MANIFEST_V4 and (
                binding.get("runtimeArtifact") != "qRuntimeRelease"
                or binding.get("suites") != list(bound_suites)):
            errors.append("manifest: v4 binding must name runtimeArtifact=qRuntimeRelease and exactly the route-count/cold-start/warm suites")
        for rel in bound_suites:
            try:
                summary = json.loads((ROOT / rel).read_text())
            except Exception:
                if manifest.get("format") == MANIFEST_V4:
                    errors.append(f"manifest: runtime-bound v4 suite summary unreadable: {rel}")
                continue  # missing/broken summaries are reported by their own checks below
            recorded = summary.get("binaryHashes")
            kind, message = binding_finding(
                manifest.get("format"),
                recorded.get("target/release/velqu-runtime") if isinstance(recorded, dict) else None,
                manifest_runtime, rel, binding.get("mode"))
            if kind == "note":
                print(f"note: {message}", file=sys.stderr)
            elif kind == "error":
                errors.append(message)

        startup = manifest.get("runs", {}).get("startup", {})
        if startup.get("profile") != "benchmarks/raw/profiles/startup-10000.json":
            errors.append("manifest: startup profile reference mismatch")
        if startup.get("allocation", {}).get("status") != "captured":
            errors.append("manifest: allocation profile is not captured")
        if manifest.get("format") in (MANIFEST_V3, MANIFEST_V4):
            warm = load("benchmarks/raw/warm/summary.json")
            if warm and (warm.get("format") not in (WARM_V4, WARM_V5) or manifest.get("runs", {}).get("warm") != {
                "runId": warm.get("runId"), "raw": warm.get("raw"),
                "repetitions": warm.get("repetitions"), "rows": len(warm.get("results", [])),
                "fixture": "warmColdFixturePack",
            }):
                errors.append("manifest: warm run does not match validated evidence")
            required_paths = {
                "warmColdFixturePack": "benchmarks/raw/packs/warm-cold-fixture.qpack",
                "warmSamples": (warm or {}).get("raw"),
                "coldSamples": (cold or {}).get("results", [{}])[0].get("raw"),
                "routeCountSamples": (route or {}).get("raw"),
                "startupProfile": "benchmarks/raw/profiles/startup-10000.json",
                "startupAllocation": "benchmarks/raw/profiles/startup-10000.alloc.json",
            }
            for name, expected in required_paths.items():
                if not expected or manifest.get("artifacts", {}).get(name, {}).get("path") != expected:
                    errors.append(f"manifest: missing or mismatched artifact binding for {name}")
            profile_data = load("benchmarks/raw/profiles/startup-10000.json") or {}
            allocation = load("benchmarks/raw/profiles/startup-10000.alloc.json")
            ready = profile_data.get("ready", {})
            stages = ready.get("stages", [])
            if (profile_data.get("status") != "captured" or ready.get("event") != "ready"
                    or not measured_duration(ready.get("startupMs")) or ready["startupMs"] == 0
                    or not stages or any(not measured_duration(stage.get("ms")) for stage in stages)
                    or "listen" not in {stage.get("stage") for stage in stages}
                    or profile_data.get("startupStages") != stages
                    or profile_data.get("termination") != "ready-line-bounded"
                    or startup.get("termination") != profile_data["termination"]):
                errors.append("manifest: startup profile lacks a valid readiness measurement")
            captured = profile_data.get("allocation", {})
            if (not allocation or captured.get("status") != "captured"
                    or captured.get("counts") != allocation or startup.get("allocation") != captured):
                errors.append("manifest: startup allocation does not match captured sidecar")
    except Exception as exc:
        errors.append(f"manifest: validation failed: {exc}")

if route:
    rows = raw_rows(route, "route-count")
    expected = route.get("samples")
    for result in route.get("results", []):
        cell = (result.get("candidate"), result.get("routes"))
        count = sum(1 for r in rows if (r.get("candidate"), r.get("n")) == cell)
        if expected is not None and count != expected:
            errors.append(f"route-count: {cell} has {count} raw rows, expected {expected}")
        if result.get("samples") != count - int(result.get("failures", 0)):
            errors.append(f"route-count: summary sample count mismatch for {cell}")

# M25-002-C codec instrumentation evidence: strict checks — every cell timed,
# every sample correct, allocator deltas present, hashes matched.
codec_summary = load("benchmarks/raw/codec-c/codec-summary.json")
if codec_summary:
    codec_raw_rel = "benchmarks/raw/codec-c/codec.jsonl"
    codec_raw_path = ROOT / codec_raw_rel
    required_row_fields = [
        "runId", "case", "candidate", "i", "ok", "inBytes", "outBytes",
        "us", "totalUs", "codecUs", "engineUs", "cpuUserUs", "cpuSystemUs", "cpuUs",
        "bridgeAccessUs", "bridgeHostCalls", "bridgeMaterializedFields",
        "bridgeMaterializedBytes", "allocMallocCalls", "allocCallocCalls",
        "allocReallocCalls", "allocFreeCalls", "allocAllocatedBytes",
        "allocReallocatedBytes",
    ]
    if codec_summary.get("format") != "velqu-codec-bench-v2":
        errors.append("codec-c: summary format is not velqu-codec-bench-v2")
    if not str(codec_summary.get("instrumentation", {}).get("allocator", "")).startswith("captured"):
        errors.append("codec-c: allocator instrumentation is not captured")
    rows = []
    if not codec_raw_path.is_file():
        errors.append(f"codec-c: raw path does not exist: {codec_raw_rel}")
    else:
        for line in codec_raw_path.read_text().splitlines():
            if line.strip():
                try:
                    rows.append(json.loads(line))
                except Exception as exc:
                    errors.append(f"codec-c: invalid raw JSONL row: {exc}")
    iters = codec_summary.get("iters")
    cell_keys = {(r.get("case"), r.get("candidate")) for r in rows}
    summary_keys = {(c.get("case"), c.get("candidate")) for c in codec_summary.get("cases", [])}
    if cell_keys != summary_keys:
        errors.append("codec-c: raw case/candidate cells do not match summary cells")
    for cell in sorted(cell_keys):
        cell_rows = [r for r in rows if (r.get("case"), r.get("candidate")) == cell]
        if iters is not None and len(cell_rows) != iters:
            errors.append(f"codec-c: {cell} has {len(cell_rows)} raw rows, expected {iters}")
        for r in cell_rows:
            for field in required_row_fields:
                if field not in r:
                    errors.append(f"codec-c: {cell} row {r.get('i')} missing field {field}")
                    break
            if not r.get("ok"):
                errors.append(f"codec-c: {cell} row {r.get('i')} is not correct")
                break
            if r.get("allocMallocCalls") is None or r.get("allocAllocatedBytes") is None:
                errors.append(f"codec-c: {cell} row {r.get('i')} has null allocator deltas")
                break
    for c in codec_summary.get("cases", []):
        if c.get("status") != "OK" or c.get("correct") != c.get("samples"):
            errors.append(f"codec-c: cell {c.get('case')}/{c.get('candidate')} is not fully OK")
        for metric in ("totalUs", "codecUs", "engineUs", "cpuUs", "bridgeAccessUs", "allocAllocatedBytes", "allocCalls"):
            stats = c.get("metrics", {}).get(metric, {})
            for stat in ("n", "mean", "p50", "p95", "p99"):
                if stat not in stats:
                    errors.append(f"codec-c: {c.get('case')}/{c.get('candidate')} metric {metric} missing {stat}")
    evidence_path = ROOT / "benchmarks/raw/codec-c/evidence.json"
    if not evidence_path.is_file():
        errors.append("codec-c: missing evidence.json")
    else:
        try:
            evidence = json.loads(evidence_path.read_text())
            for entry in evidence.get("files", []):
                path = ROOT / entry.get("path", "")
                if not path.is_file():
                    errors.append(f"codec-c: evidence file missing: {entry.get('path')}")
                elif entry.get("sha256") not in (None, "written-at-tracer-exit"):
                    if entry["sha256"] != hashlib.sha256(path.read_bytes()).hexdigest():
                        errors.append(f"codec-c: hash mismatch for {entry.get('path')}")
        except Exception as exc:
            errors.append(f"codec-c: invalid evidence JSON: {exc}")
    alloc_profile = ROOT / "benchmarks/raw/codec-c/codec.alloc.json"
    if not alloc_profile.is_file():
        errors.append("codec-c: missing final allocator profile codec.alloc.json")
    else:
        try:
            profile = json.loads(alloc_profile.read_text())
            for field in ("mallocCalls", "callocCalls", "reallocCalls", "freeCalls", "allocatedBytes", "reallocatedBytes"):
                if field not in profile:
                    errors.append(f"codec-c: allocator profile missing {field}")
        except Exception as exc:
            errors.append(f"codec-c: invalid allocator profile JSON: {exc}")
    if not (ROOT / "benchmarks/raw/codec-c/codec.process.time.txt").is_file():
        errors.append("codec-c: missing /usr/bin/time process capture")

if __name__ == "__main__":
    print(json.dumps({"errors": errors}, indent=2))
    sys.exit(1 if errors else 0)
