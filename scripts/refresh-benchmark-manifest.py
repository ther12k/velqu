#!/usr/bin/env python3
"""Refresh benchmarks/manifest.json from current evidence and build artifacts.

Canonical capture flow (#1429): the manifest must describe the exact binary
that produced the committed evidence. This script therefore refuses to
produce a manifest that lies:

  1. refuses ambient RUSTFLAGS/CFLAGS beyond the canonical remaps — composed
     ambient flags silently break byte identity with `bun run verify` and
     release packets;
  2. refuses uncommitted changes under the binary/pack/harness inputs — the
     manifest's commit field must describe the tree that was built;
  3. builds the canonical release pair itself (cargo build --release
     -p velqu-runtime -p q-bytecode-tool, the REBUILD.md §3 / ga-native-repro
     mode) so the hashed binary is never a stale or wrong-mode artifact left
     in target/ by an unrelated earlier build — a `--workspace` build of the
     same tree produces a byte-different velqu-runtime;
  4. refuses to bind evidence recorded by a different binary: every suite
     summary records binaryHashes and must match the freshly built hash.
     This makes a repeat of the 2026-09-16 refresh (which bound 09-10 runs
     to a 09-16 binary — see
     docs/reports/benchmark-manifest-capture-integrity.md) mechanically
     impossible.

Run at an evidence checkpoint after `scripts/benchmark` has recaptured the
full suite.
"""
import hashlib
import json
import os
import platform
import re
import subprocess
import sys
import tempfile
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
CANONICAL_BUILD = ["cargo", "build", "--locked", "--release", "-p", "velqu-runtime", "-p", "q-bytecode-tool"]
# Everything that feeds the binary, the packs, or the harness. Evidence
# OUTPUTS (benchmarks/raw/**, summaries, reports) may be dirty — they are
# what is being captured.
INPUT_PATHS = [
    "crates", "packages", "examples", "baselines", "scripts",
    "benchmarks/harness", "benchmarks/type-scale/measure.ts",
    "Cargo.toml", "Cargo.lock", ".cargo",
]
SUMMARIES = [
    "benchmarks/raw/route-count/summary.json",
    "benchmarks/raw/cold-start/summary.json",
    "benchmarks/raw/warm/summary.json",
]

def die(msg):
    print(f"refresh-benchmark-manifest: {msg}", file=sys.stderr)
    sys.exit(1)

def sha256(path):
    h = hashlib.sha256()
    with path.open('rb') as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b''):
            h.update(chunk)
    return h.hexdigest()

def read_json(rel):
    return json.loads((ROOT / rel).read_text())

def version(command):
    return subprocess.run(command, cwd=ROOT, capture_output=True, text=True, check=True).stdout.splitlines()[0]


def cpu_model():
    for line in Path('/proc/cpuinfo').read_text().splitlines():
        key, _, value = line.partition(':')
        if key.strip() == 'model name':
            return value.strip()
    return platform.processor() or 'unavailable'

if len(sys.argv) != 2 or not re.fullmatch(r'[0-9a-f]{40}', sys.argv[1]):
    raise SystemExit('Usage: refresh-benchmark-manifest.py <commit captured by scripts/benchmark>')
commit = sys.argv[1]
if commit != version(['git', 'rev-parse', '--verify', 'HEAD']):
    raise SystemExit('HEAD no longer matches the benchmark capture commit')

# --- #1429 guards (see module docstring) ---
_src = str(ROOT)
for _var, _want in (("RUSTFLAGS", f"--remap-path-prefix={_src}=/velqu-src"),
                    ("CFLAGS", f"-ffile-prefix-map={_src}=/velqu-src -fdebug-prefix-map={_src}=/velqu-src")):
    _got = os.environ.get(_var, "").strip()
    if _got and _got != _want:
        die(f"ambient {_var}={_got!r} differs from the canonical remaps; unset it or export exactly {_want!r}")
_dirty = subprocess.run(["git", "status", "--porcelain", "--", *INPUT_PATHS],
                        cwd=ROOT, capture_output=True, text=True).stdout.strip()
if _dirty:
    die("uncommitted changes under build inputs — manifest commit would not describe the built tree:\n" + _dirty)
_env = dict(os.environ)
_env["RUSTFLAGS"] = f"--remap-path-prefix={_src}=/velqu-src"
_env["CFLAGS"] = f"-ffile-prefix-map={_src}=/velqu-src -fdebug-prefix-map={_src}=/velqu-src"
if subprocess.run(CANONICAL_BUILD, cwd=ROOT, env=_env).returncode != 0:
    die("canonical release build failed: " + " ".join(CANONICAL_BUILD))
_runtime_hash = sha256(ROOT / "target/release/velqu-runtime")
for _rel in SUMMARIES:
    if not (ROOT / _rel).is_file():
        die(f"missing {_rel} — run scripts/benchmark to capture the full suite first")
    _hashes = read_json(_rel).get("binaryHashes")
    _recorded = _hashes.get("target/release/velqu-runtime") if isinstance(_hashes, dict) else None
    if not (isinstance(_recorded, str) and re.fullmatch(r'[0-9a-f]{64}', _recorded)):
        die(f"{_rel} does not record a valid binaryHashes runtime digest — rerun scripts/benchmark with the updated harness")
    if _recorded != _runtime_hash:
        die(f"{_rel} records harness binary {_recorded[:12]}... but canonical build hashes "
            f"{_runtime_hash[:12]}... — evidence was produced by a different binary; recapture required")

warm = read_json('benchmarks/raw/warm/summary.json')
cold = read_json('benchmarks/raw/cold-start/summary.json')
route = read_json('benchmarks/raw/route-count/summary.json')
profile = read_json('benchmarks/raw/profiles/startup-10000.json')

def artifact(rel):
    path = ROOT / rel
    return {'path': rel, 'sha256': sha256(path)}

manifest = {
    # v4 = first format claiming runtime binding (committed v3 predates
    # warm/cold recording and stays legacy-unbound in the validator).
    'format': 'velqu-benchmark-manifest-v4',
    'binding': {
        'mode': 'runtime-bound',
        'runtimeArtifact': 'qRuntimeRelease',
        'suites': SUMMARIES,
    },
    'generatedAt': datetime.now(timezone.utc).isoformat().replace('+00:00', 'Z'),
    'commit': commit,
    'environment': {
        'platform': platform.platform(),
        'kernel': platform.release(),
        'cpu': cpu_model(),
        'bunVersion': version(['bun', '--version']),
        'typescriptVersion': '5.9.3',
        'rustcVersion': version(['rustc', '--version']),
        'pinnedEngine': 'quickjs-ng 0.18.0 via rquickjs 0.15.0',
        # #1429: the release binary's build mode is part of its identity —
        # workspace-wide feature unification produces a different binary.
        'buildCommand': ' '.join(CANONICAL_BUILD),
        'loadGenerator': 'benchmarks/harness/warm.ts, cold-start.ts, route-count.ts',
        'startupProfiler': 'scripts/capture-startup-profile.py',
        'allocatorProfiler': 'scripts/alloc-tracer.c via LD_PRELOAD',
        'perfEventParanoid': Path('/proc/sys/kernel/perf_event_paranoid').read_text().strip() if Path('/proc/sys/kernel/perf_event_paranoid').is_file() else 'unavailable',
    },
    'artifacts': dict(
        [
            ('qRuntimeRelease', artifact('target/release/velqu-runtime')),
            ('proofPack', artifact('examples/proof/dist/app.qpack')),
            ('warmColdFixturePack', artifact('benchmarks/raw/packs/warm-cold-fixture.qpack')),
            ('warmSamples', artifact(warm['raw'])),
            ('coldSamples', artifact(cold['results'][0]['raw'])),
            ('routeCountSamples', artifact(route['raw'])),
            ('startupProfile', artifact('benchmarks/raw/profiles/startup-10000.json')),
            ('startupAllocation', artifact('benchmarks/raw/profiles/startup-10000.alloc.json')),
            # M26-010-A: the full five-size route-count ladder
        ]
        + [
            (f'routeCountPack{n}', artifact(f'benchmarks/raw/packs/app-{n}.qpack'))
            for n in (25, 100, 1000, 5000, 10000)
        ]
        + [
            (f'routeCountBytecodePack{n}', artifact(f'benchmarks/raw/packs/app-{n}-bc.qpack'))
            for n in (25, 100, 1000, 5000, 10000)
        ]
    ),
    'runs': {
        'warm': {'runId': warm['runId'], 'repetitions': warm['repetitions'], 'rows': len(warm['results']), 'raw': warm['raw'], 'fixture': 'warmColdFixturePack'},
        'cold': {'runId': cold['runId'], 'samplesPer': cold['samplesPer'], 'rows': len(cold['results']) * cold['samplesPer'], 'raw': cold['results'][0]['raw'], 'fixture': 'warmColdFixturePack'},
        'routeCount': {'runId': route['runId'], 'samples': route['samples'], 'rows': len(route['results']) * route['samples'], 'raw': route['raw']},
        'startup': {'profile': 'benchmarks/raw/profiles/startup-10000.json', 'allocation': profile['allocation'], 'termination': profile.get('termination')},
    },
    'evidence': {
        'coldStartSummary': 'benchmarks/raw/cold-start/summary.json',
        'routeCountSummary': 'benchmarks/raw/route-count/summary.json',
        'warmSummary': 'benchmarks/raw/warm/summary.json',
        'bridgeSummary': 'benchmarks/raw/bridge/bridge-summary.json',
        'codecSummary': 'benchmarks/raw/codec/codec-summary.json',
        'codecEvidence': 'benchmarks/raw/codec/evidence.json',
        'typeScaleResults': 'benchmarks/type-scale/results.json',
        'startupProfile': 'benchmarks/raw/profiles/startup-10000.json',
        'allocationProfile': 'benchmarks/raw/profiles/startup-10000.alloc.json',
        'reports': ['docs/reports/cold-start-report.md', 'docs/reports/warm-performance-report.md'],
        'validator': 'scripts/validate-benchmark-evidence.py',
        'reportGenerator': 'scripts/generate-benchmark-reports.py',
    },
}
path = ROOT / 'benchmarks/manifest.json'
with tempfile.TemporaryDirectory(dir=path.parent) as scratch:
    staged = Path(scratch) / path.name
    staged.write_text(json.dumps(manifest, indent=2) + '\n')
    subprocess.run(
        [sys.executable, str(ROOT / 'scripts/validate-benchmark-evidence.py'), str(staged)],
        cwd=ROOT, env={**os.environ, 'CI': 'false'}, check=True,
    )
    staged.replace(path)
print(json.dumps({'commit': commit, 'format': manifest['format']}, indent=2))
