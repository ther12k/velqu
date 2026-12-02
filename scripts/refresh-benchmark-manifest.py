#!/usr/bin/env python3
"""Refresh benchmarks/manifest.json from current evidence and build artifacts."""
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
warm = read_json('benchmarks/raw/warm/summary.json')
cold = read_json('benchmarks/raw/cold-start/summary.json')
route = read_json('benchmarks/raw/route-count/summary.json')
profile = read_json('benchmarks/raw/profiles/startup-10000.json')

def artifact(rel):
    path = ROOT / rel
    return {'path': rel, 'sha256': sha256(path)}

manifest = {
    'format': 'velqu-benchmark-manifest-v3',
    'generatedAt': datetime.now(timezone.utc).isoformat().replace('+00:00', 'Z'),
    'commit': commit,
    'environment': {
        'platform': platform.platform(),
        'kernel': platform.release(),
        'cpu': cpu_model(),
        'bunVersion': version(['bun', '--version']),
        'typescriptVersion': '5.9.3',
        'rustcVersion': version(['rustc', '--version']),
        'pinnedEngine': 'quickjs-ng 0.15.1 via rquickjs 0.12.2',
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
