/**
 * Master benchmark runner (scripts/benchmark).
 * Runs the full reproducible benchmark suite:
 * 1. Build proof and scale packs
 * 2. Bridge microbenchmark (strategy A vs B)
 * 3. Cold-start suite (C0–C5 fresh-process)
 * 4. Route-count scaling suite (25/100/1,000/5,000/10,000 routes)
 * 5. Warm throughput & latency suite
 * 6. TypeScript type-system scale suite (100, 500, 1,000 routes)
 * 7. Emits benchmarks/manifest.json with all hashes and environment details.
 */

import { copyFileSync } from "node:fs";

const ROOT = import.meta.dir + "/../..";

async function run(name: string, cmd: string[]) {
  console.log(`\n>>> [BENCHMARK] ${name}...`);
  const t0 = performance.now();
  const proc = Bun.spawn(cmd, { cwd: ROOT, stdout: "inherit", stderr: "inherit" });
  const code = await proc.exited;
  if (code !== 0) throw new Error(`${name} failed with exit code ${code}`);
  console.log(`<<< ${name} completed in ${Math.round(performance.now() - t0)}ms`);
}

async function main() {
  const commit = process.argv[2];
  if (!commit || !/^[0-9a-f]{40}$/.test(commit)) {
    throw new Error("Run scripts/benchmark to capture from a clean commit");
  }
  console.log("=== Velqu Master Benchmark Suite ===");

  // Retain the timed fixture before the CLI restores its canonical proof pack.
  await run("Build Packs", ["bun", "benchmarks/harness/build-proof-pack.ts", "fixture"]);
  for (const routes of [25, 100, 1000, 5000, 10000]) {
    await run(`Build Scale Pack (${routes})`, ["bun", "benchmarks/harness/build-proof-pack.ts", String(routes)]);
    await run(`Embed Bytecode (${routes})`, [
      "./target/release/velqu-bytecode", "embed",
      "--pack", `benchmarks/raw/packs/app-${routes}.qpack`,
      "--out", `benchmarks/raw/packs/app-${routes}-bc.qpack`,
    ]);
  }
  copyFileSync(`${ROOT}/examples/proof/dist/app.qpack`, `${ROOT}/benchmarks/raw/packs/warm-cold-fixture.qpack`);

  // 2. Bridge benchmark
  await run("Bridge Microbenchmark", ["./target/release/q-bridge-bench", "--out-dir", "benchmarks/raw/bridge", "--iters", "2000"]);

  // 2b. Codec strategy benchmark (M25-002): quickjs-json vs generic-rust vs
  // generated schema-aware projection (prototype; direct byte scanning is M25-004)
  await run("Codec Strategy Benchmark", ["./target/release/q-codec-bench", "--out-dir", "benchmarks/raw/codec", "--iters", "2000"]);

  // 3. Cold-start benchmark
  await run("Cold-Start Suite", ["bun", "benchmarks/harness/cold-start.ts", "--samples=60"]);

  // 4. Route-count scaling
  await run("Route-Count Scaling Suite", ["bun", "benchmarks/harness/route-count.ts", "--samples=40"]);

  // 5. Warm load
  await run("Warm-Load Suite", ["bun", "benchmarks/harness/warm.ts"]);

  // 6. Startup/allocation profile for the largest JSON pack. The profiler
  // records tool availability and raw output; it never fabricates counters.
  await run("10,000-route Startup Profile", ["python3", "scripts/capture-startup-profile.py", "benchmarks/raw/packs/app-10000.qpack", "benchmarks/raw/profiles/startup-10000.json"]);

  // 7. TypeScript scale
  await run("TypeScript Scale Suite", ["bun", "benchmarks/type-scale/measure.ts"]);

  // 7b. Stage 1 leaves the harness fixture pack at examples/proof/dist/app.qpack,
  // but the manifest's proofPack artifact is the CLI-built canonical pack that
  // scripts/verify rebuilds deterministically (M26-007-D). Rebuild it before
  // hashing, or every battery-then-verify sequence fails the hash check (#1303).
  await run("Restore Canonical Proof Pack", ["bun", "packages/cli/src/index.ts", "build", "--project", "examples/proof"]);

  // 8. Validate and publish the manifest, then regenerate the reports.
  await run("Refresh Evidence Manifest", ["python3", "scripts/refresh-benchmark-manifest.py", commit]);
  await run("Generate Benchmark Reports", ["python3", "scripts/generate-benchmark-reports.py"]);
  console.log("\n=== All Benchmarks Complete: wrote benchmarks/manifest.json ===");
}

await main();
