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
  expect(r.terminal.success).toBe(r.started);
  expect(r.errors).toBe(0);
  expect(r.goodputRps).toBe(r.attemptRps);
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
  expect(r.terminal.transportError).toBe(r.started);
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
  expect(r.terminal.validationError).toBe(r.started);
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
  expect(r.terminal.success).toBe(r.started);
});
