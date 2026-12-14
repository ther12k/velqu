/**
 * Bounded candidate teardown for the warm harness.
 *
 * A candidate that ignores SIGTERM must never hang the benchmark on an
 * unbounded `await proc.exited`: teardown waits a bounded grace, escalates
 * to SIGKILL, waits a second bounded grace, and otherwise reports a
 * teardown failure result (the measured cell is recorded as failed)
 * instead of blocking forever.
 */

export interface TerminableProcess {
  exitCode: number | null;
  exited: Promise<number>;
  kill: (signal?: string) => void;
  unref?: () => void;
}

export interface TeardownResult {
  exited: boolean;
  /** Signal that ended the process, or null if it had already exited / never did. */
  signal: "SIGTERM" | "SIGKILL" | null;
  escalated: boolean;
  durationMs: number;
  exitCode: number | null;
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

async function waitExit(proc: TerminableProcess, ms: number): Promise<boolean> {
  if (proc.exitCode !== null) return true;
  return Promise.race([
    proc.exited.then(() => true, () => true),
    sleep(ms).then(() => proc.exitCode !== null),
  ]);
}

export async function terminateProcess(
  proc: TerminableProcess,
  options: { graceMs?: number; killWaitMs?: number } = {},
): Promise<TeardownResult> {
  const graceMs = options.graceMs ?? 5_000;
  const killWaitMs = options.killWaitMs ?? graceMs;
  for (const [name, value] of [["graceMs", graceMs], ["killWaitMs", killWaitMs]] as const) {
    if (!Number.isFinite(value) || value < 0) throw new Error(`${name} must be a non-negative finite number`);
  }
  const start = performance.now();
  const done = (exited: boolean, signal: TeardownResult["signal"], escalated: boolean): TeardownResult => ({
    exited,
    signal,
    escalated,
    durationMs: Math.round((performance.now() - start) * 10) / 10,
    exitCode: proc.exitCode,
  });

  if (proc.exitCode !== null) return done(true, null, false);

  try { proc.kill("SIGTERM"); } catch { /* already gone */ }
  if (await waitExit(proc, graceMs)) return done(true, "SIGTERM", false);

  try { proc.kill("SIGKILL"); } catch { /* already gone */ }
  if (await waitExit(proc, killWaitMs)) return done(true, "SIGKILL", true);

  // Still alive after SIGKILL grace (e.g. uninterruptible sleep): report
  // the failure and detach so it cannot keep the harness process alive.
  try { proc.unref?.(); } catch { /* best effort */ }
  return done(false, null, true);
}

export interface CellOutcome {
  valid?: boolean;
  teardown?: TeardownResult;
}

export interface CellRunResult<R> {
  rows: R[];
  /** True when a teardown failure stopped the run before all jobs ran. */
  stoppedEarly: boolean;
  /** Index of the job whose teardown failed, or null. */
  stopIndex: number | null;
}

/**
 * Run benchmark cells sequentially, stopping the whole run after a cell
 * whose candidate survived bounded teardown (still alive after SIGKILL
 * grace). Isolation is unrecovered at that point — a leaked candidate may
 * still hold CPU/port/memory — so no later candidate may start and later
 * cells must not be measured as if isolated. `onRow` is awaited for every
 * row (including the failed one) before the stop decision, so partial
 * evidence is persisted before the run stops.
 */
export async function runCellsUntilTeardownFailure<J, R extends CellOutcome>(
  jobs: readonly J[],
  run: (job: J, index: number) => Promise<R>,
  onRow?: (row: R, index: number) => void | Promise<void>,
): Promise<CellRunResult<R>> {
  const rows: R[] = [];
  for (let index = 0; index < jobs.length; index++) {
    const row = await run(jobs[index], index);
    rows.push(row);
    await onRow?.(row, index);
    if (row.teardown && !row.teardown.exited) {
      return { rows, stoppedEarly: true, stopIndex: index };
    }
  }
  return { rows, stoppedEarly: false, stopIndex: null };
}
