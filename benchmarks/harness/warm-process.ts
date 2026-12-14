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
