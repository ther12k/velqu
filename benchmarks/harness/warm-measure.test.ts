import { expect, test } from "bun:test";
import { measureWarmLoad } from "./warm-measure";

const base = {
  url: "http://127.0.0.1/",
  concurrency: 1,
  durationMs: 120,
  requestTimeoutMs: 1_000,
  warmupRequests: 0,
};

function accounting(r: Awaited<ReturnType<typeof measureWarmLoad>>) {
  expect(r.started).toBe(r.terminalTotal + r.outstanding);
  expect(r.outstanding).toBe(0);
  expect(r.scheduled).toBe(r.started);
  expect(r.errors).toBe(r.terminalTotal - r.terminal.success);
  expect(r.successfulRequests).toBe(r.terminal.success);
}

test("100% success: goodput equals attempts, full-body latency recorded", async () => {
  const r = await measureWarmLoad({ ...base, fetchFn: async () => new Response("ok") });
  accounting(r);
  // Strict window bound: at most the final in-flight request is cancelled.
  expect(r.terminal.success).toBeGreaterThanOrEqual(r.started - 1);
  expect(r.terminal.cancelled).toBeLessThanOrEqual(1);
  expect(r.errors).toBe(r.terminal.cancelled);
  expect(r.p50Us).not.toBeNull();
  expect(r.headersP50Us).not.toBeNull();
  expect(r.methodologyVersion).toBe("warm-v6-goodput-accounting");
});

test("partial HTTP errors are not goodput", async () => {
  let n = 0;
  const r = await measureWarmLoad({
    ...base,
    fetchFn: async () => (++n % 2 === 0 ? new Response("no", { status: 503 }) : new Response("ok")),
  });
  accounting(r);
  expect(r.terminal.httpError).toBeGreaterThan(0);
  expect(r.terminal.success).toBeGreaterThan(0);
  expect(r.goodputRps).toBeLessThan(r.attemptRps);
});

test("transport error is its own category", async () => {
  const r = await measureWarmLoad({
    ...base,
    fetchFn: async () => { throw new Error("connection refused"); },
  });
  accounting(r);
  expect(r.terminal.transportError).toBeGreaterThanOrEqual(r.started - 1);
  expect(r.terminal.cancelled).toBeLessThanOrEqual(1);
  expect(r.goodputRps).toBe(0);
  expect(r.p50Us).toBeNull();
});

test("fast headers slow body: full-body latency exceeds time-to-headers", async () => {
  const r = await measureWarmLoad({
    ...base, durationMs: 300,
    fetchFn: async () => new Response(new ReadableStream({
      async pull(controller) {
        await Bun.sleep(40);
        controller.enqueue(new TextEncoder().encode("ok"));
        controller.close();
      },
    })),
  });
  accounting(r);
  expect(r.terminal.success).toBeGreaterThan(0);
  expect(r.p50Us!).toBeGreaterThan(r.headersP50Us! + 20_000);
});

test("unfinished body hits per-request deadline as timeout", async () => {
  const r = await measureWarmLoad({
    ...base, durationMs: 400, requestTimeoutMs: 60,
    fetchFn: async (_url, { signal }) => new Response(new ReadableStream({
      start(controller) {
        signal.addEventListener("abort", () => controller.error(new Error("aborted")));
      },
    })),
  });
  accounting(r);
  // Final request may start close enough to window end to be cancelled
  // by the window bound instead of its own deadline; all others timeout.
  expect(r.terminal.timeout).toBeGreaterThanOrEqual(r.started - 1);
  expect(r.terminal.timeout + r.terminal.cancelled).toBe(r.started);
  expect(r.terminal.success).toBe(0);
});

test("invalid body is validationError, not success", async () => {
  const r = await measureWarmLoad({
    ...base,
    validateBody: (body) => new TextDecoder().decode(body) === "ok",
    fetchFn: async () => new Response("garbage"),
  });
  accounting(r);
  expect(r.terminal.validationError).toBeGreaterThanOrEqual(r.started - 1);
  expect(r.terminal.cancelled).toBeLessThanOrEqual(1);
  expect(r.goodputRps).toBe(0);
});

test("request crossing window end is cancelled, distinct from timeout", async () => {
  const r = await measureWarmLoad({
    ...base, durationMs: 100, requestTimeoutMs: 10_000,
    fetchFn: async (_url, { signal }) => new Promise<Response>((_resolve, reject) => {
      signal.addEventListener("abort", () => reject(new Error("aborted")));
    }),
  });
  accounting(r);
  expect(r.terminal.cancelled).toBe(1);
  expect(r.terminal.timeout).toBe(0);
  expect(r.elapsedMs).toBeLessThan(1_000);
});

test("warm-up counted separately and excluded from rates", async () => {
  const r = await measureWarmLoad({
    ...base, warmupRequests: 5,
    fetchFn: async () => new Response("ok"),
  });
  accounting(r);
  expect(r.warmup).toEqual({ scheduled: 5, started: 5, success: 5, errors: 0 });
  expect(r.terminal.success).toBeGreaterThanOrEqual(r.started - 1);
});

test("body completing after deadline is timeout even if timer callback lags (fake clock)", async () => {
  let t = 0;
  const r = await measureWarmLoad({
    ...base, durationMs: 120, requestTimeoutMs: 50, now: () => t,
    fetchFn: async () => { t += 200; return new Response("ok"); },
  });
  accounting(r);
  expect(r.started).toBe(1);
  expect(r.terminal.timeout).toBe(1);
  expect(r.terminal.success).toBe(0);
});

test("body completing after window end is cancelled even if timer callback lags (fake clock)", async () => {
  let t = 0;
  const r = await measureWarmLoad({
    ...base, durationMs: 120, requestTimeoutMs: 10_000, now: () => t,
    fetchFn: async () => { t += 200; return new Response("ok"); },
  });
  accounting(r);
  expect(r.terminal.cancelled).toBe(1);
  expect(r.terminal.success).toBe(0);
});

test("validator exception is validationError, not transportError", async () => {
  const r = await measureWarmLoad({
    ...base,
    validateBody: (body) => JSON.parse(new TextDecoder().decode(body)).ok === true,
    fetchFn: async () => new Response("not json"),
  });
  accounting(r);
  expect(r.terminal.validationError).toBeGreaterThanOrEqual(r.started - 1);
  expect(r.terminal.transportError).toBe(0);
});

test("slow validator does not inflate full-body latency", async () => {
  const r = await measureWarmLoad({
    ...base, durationMs: 200,
    validateBody: () => { const end = performance.now() + 30; while (performance.now() < end) {} return true; },
    fetchFn: async () => new Response("ok"),
  });
  accounting(r);
  expect(r.terminal.success).toBeGreaterThan(0);
  expect(r.p50Us!).toBeLessThan(20_000);
});

test("fetch ignoring abort is bounded by window-end settlement guard", async () => {
  const r = await measureWarmLoad({
    ...base, durationMs: 150, requestTimeoutMs: 10_000,
    fetchFn: async () => new Promise<Response>(() => {}),
  });
  accounting(r);
  expect(r.terminal.cancelled).toBe(1);
  expect(r.elapsedMs).toBeLessThan(1_000);
});

test("invalid configuration fails fast", async () => {
  await expect(measureWarmLoad({ ...base, concurrency: 0, fetchFn: async () => new Response("ok") })).rejects.toThrow();
  await expect(measureWarmLoad({ ...base, durationMs: Number.NaN, fetchFn: async () => new Response("ok") })).rejects.toThrow();
  await expect(measureWarmLoad({ ...base, warmupRequests: -1, fetchFn: async () => new Response("ok") })).rejects.toThrow();
});

// --- Astra round-2 regressions: absolute timestamp is sole authority ---

function earlyOnceTimers(maxDelay: number) {
  let firedEarly = false;
  return {
    setTimeout: (fn: () => void, ms: number) => {
      if (!firedEarly && ms <= maxDelay) {
        firedEarly = true;
        return setTimeout(fn, 0); // wakes far before its target
      }
      return setTimeout(fn, ms);
    },
    clearTimeout: (h: unknown) => clearTimeout(h as ReturnType<typeof setTimeout>),
  };
}

test("abort timer firing early does not prematurely timeout", async () => {
  let abortedAtResolve: boolean | null = null;
  const r = await measureWarmLoad({
    ...base, durationMs: 300, requestTimeoutMs: 80,
    timers: earlyOnceTimers(1_000),
    fetchFn: async (_url, { signal }) => {
      await Bun.sleep(30);
      abortedAtResolve = signal.aborted;
      return new Response("ok");
    },
  });
  accounting(r);
  expect(abortedAtResolve).toBe(false);
  expect(r.terminal.success).toBeGreaterThan(0);
});

test("settlement guard firing early does not prematurely cancel", async () => {
  const r = await measureWarmLoad({
    ...base, durationMs: 100, requestTimeoutMs: 10_000,
    timers: earlyOnceTimers(1_000),
    fetchFn: async () => { await Bun.sleep(30); return new Response("ok"); },
  });
  accounting(r);
  expect(r.terminal.success).toBeGreaterThan(0);
  expect(r.terminal.cancelled).toBeLessThanOrEqual(1);
});

test("validator crossing deadline does not change category (true/false/throw)", async () => {
  for (const [validate, category] of [
    [() => true, "success"],
    [() => false, "validationError"],
    [() => { throw new Error("bad"); }, "validationError"],
  ] as const) {
    let t = 0;
    const r = await measureWarmLoad({
      ...base, durationMs: 1_000, requestTimeoutMs: 50, now: () => t,
      validateBody: () => { t += 100; return validate(); },
      fetchFn: async () => { t += 10; return new Response("ok"); },
    });
    accounting(r);
    expect(r.terminal[category]).toBeGreaterThan(0);
    expect(r.terminal.timeout).toBe(0);
  }
});

test("warm-up fetch ignoring abort fails bounded", async () => {
  const start = performance.now();
  await expect(measureWarmLoad({
    ...base, warmupRequests: 1, requestTimeoutMs: 60,
    fetchFn: async () => new Promise<Response>(() => {}),
  })).rejects.toThrow(/warm-up/);
  expect(performance.now() - start).toBeLessThan(2_000);
});

test("warm-up body ignoring abort fails bounded", async () => {
  await expect(measureWarmLoad({
    ...base, warmupRequests: 1, requestTimeoutMs: 60,
    fetchFn: async () => new Response(new ReadableStream({ start() {} })),
  })).rejects.toThrow(/warm-up/);
});

test("warm-up completing after absolute deadline counts as error", async () => {
  let t = 0;
  let first = true;
  const r = await measureWarmLoad({
    ...base, warmupRequests: 1, requestTimeoutMs: 50, now: () => t,
    fetchFn: async () => { if (first) { first = false; t += 200; } else t += 10; return new Response("ok"); },
  });
  accounting(r);
  expect(r.warmup).toEqual({ scheduled: 1, started: 1, success: 0, errors: 1 });
});

// --- Astra 9.3 regression: guard-first ordering must still abort ---

/** Delay only the first scheduled timer (the abort timer), so the
 * settlement guard fires first and wins the race. */
function delayFirstTimers(extraMs: number) {
  let first = true;
  return {
    setTimeout: (fn: () => void, ms: number) => {
      if (first) { first = false; return setTimeout(fn, ms + extraMs); }
      return setTimeout(fn, ms);
    },
    clearTimeout: (h: unknown) => clearTimeout(h as ReturnType<typeof setTimeout>),
  };
}

test("guard winning before abort timer still aborts the request", async () => {
  let signal: AbortSignal | null = null;
  const r = await measureWarmLoad({
    ...base, durationMs: 100, requestTimeoutMs: 10_000,
    timers: delayFirstTimers(5_000),
    fetchFn: async (_url, init) => {
      signal = init.signal;
      return new Promise<Response>((_resolve, reject) => {
        init.signal.addEventListener("abort", () => reject(new Error("aborted")));
      });
    },
  });
  accounting(r);
  expect(r.terminal.cancelled).toBe(1);
  // Guard resolved first; finally cancelled the lagging abort timer,
  // so the signal is aborted only if the guard aborted directly.
  expect(signal!.aborted).toBe(true);
});

test("warm-up guard winning before abort timer still aborts", async () => {
  let signal: AbortSignal | null = null;
  await expect(measureWarmLoad({
    ...base, warmupRequests: 1, requestTimeoutMs: 60,
    timers: delayFirstTimers(5_000),
    fetchFn: async (_url, init) => {
      signal = init.signal;
      return new Promise<Response>((_resolve, reject) => {
        init.signal.addEventListener("abort", () => reject(new Error("aborted")));
      });
    },
  })).rejects.toThrow(/warm-up/);
  expect(signal!.aborted).toBe(true);
});
