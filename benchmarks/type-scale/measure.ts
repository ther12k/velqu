/**
 * Type-system scale measurement (PERF-007): fresh `tsc --noEmit` for
 * N in {100, 500, 1000}; records wall time, peak RSS, declaration size.
 */
import { $ } from "bun";
import * as fs from "node:fs";

const Ns = [100, 500, 1000];
const results: unknown[] = [];

function compile(dir: string) {
  return Bun.spawn(["./node_modules/.bin/tsc", "-p", `${dir}/tsconfig.json`, "--noEmit", "--pretty", "false"], {
    stdout: "pipe",
    stderr: "pipe",
  });
}

async function diagnostics(proc: ReturnType<typeof compile>) {
  const [code, stdout, stderr] = await Promise.all([
    proc.exited, new Response(proc.stdout).text(), new Response(proc.stderr).text(),
  ]);
  return { code, output: `${stdout}${stderr}`.trim() };
}

for (const n of Ns) {
  const dir = `benchmarks/type-scale/n${n}`;
  await $`rm -rf ${dir}`.quiet();
  await $`mkdir -p ${dir}`.quiet();
  await $`bun benchmarks/type-scale/gen.ts ${n} ${dir}`.quiet();

  const t0 = performance.now();
  const proc = compile(dir);
  // sample RSS while running
  let peakRss = 0;
  const sampler = setInterval(() => {
    try {
      const status = fs.readFileSync(`/proc/${proc.pid}/status`, "utf8");
      const m = status.match(/VmHWM:\s+(\d+) kB/);
      if (m) peakRss = Math.max(peakRss, parseInt(m[1], 10) * 1024);
    } catch {
      /* process exited */
    }
  }, 50);
  const positive = await diagnostics(proc).finally(() => clearInterval(sampler));
  const elapsedMs = performance.now() - t0;
  if (positive.code !== 0 || positive.output) {
    throw new Error(`n=${n}: expected the generated app and client to compile (exit ${positive.code}): ${positive.output}`);
  }

  const declBytes = (await Bun.file(`${dir}/api-types.ts`).arrayBuffer()).byteLength;

  // Treaty accepts strings and numbers for path interpolation, but not booleans.
  // Mutate the valid client so unrelated diagnostics cannot pass the probe.
  const client = await Bun.file(`${dir}/client.ts`).text();
  const negative = client.replace("id: 7", "id: true");
  if (negative === client) throw new Error(`n=${n}: could not construct the negative client`);
  await Bun.write(`${dir}/negative.ts`, negative);
  const neg = await diagnostics(compile(dir));
  if (neg.code === 0 || !/^.*negative\.ts\(\d+,\d+\): error TS2322: Type 'boolean' is not assignable to type 'string \| number'\.$/.test(neg.output)) {
    throw new Error(`n=${n}: expected only the parameter type error (exit ${neg.code}): ${neg.output}`);
  }

  results.push({
    routes: n,
    freshTscMs: Math.round(elapsedMs),
    peakRssBytes: peakRss,
    declarationBytes: declBytes,
    errors: null,
    negativeCaught: "CAUGHT",
  });
  console.log(`n=${n}: ${Math.round(elapsedMs)}ms, peakRSS=${(peakRss / 1048576).toFixed(1)}MiB, decl=${declBytes}B, errors=none`);
}

await Bun.write("benchmarks/type-scale/results.json", JSON.stringify({ format: "velqu-type-scale-v1", results }, null, 2));
console.log("wrote benchmarks/type-scale/results.json");
