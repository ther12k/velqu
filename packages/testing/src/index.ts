/**
 * @velqu/testing — Treaty local test adapters. The modes are LABELED and
 * reported separately (TRT-005): unit-local executes handlers in-process
 * (direct dispatcher or loopback transport) under Bun; runtime-local drives
 * the ACTUAL velqu-runtime binary over HTTP.
 */
import {
  treaty,
  type AnyRouteContract,
  type DispatchOutcome,
  type DispatchRequest,
  type TreatyClient,
  type TreatyFetch,
} from "@velqu/treaty";

// ---------------------------------------------------------------- unit-local DIRECT (M4A-004-A)

/** A route as seen by the direct unit-local dispatcher: handler + contract facts. */
export interface UnitDirectRoute {
  path: string;
  method: string;
  /**
   * Declared response statuses from the contract (route `response` keys).
   * A handler returning an undeclared status is a CONTRACT ERROR and fails
   * loud — the runtime itself can never emit an undeclared status.
   */
  responses: Record<number, unknown>;
  handle: (ctx: unknown) => Promise<unknown> | unknown;
}

export interface UnitDirectTreatyOptions {
  routes: Record<string, UnitDirectRoute>;
}

/** Raised when a unit-local handler produces a status the contract never declared. */
export class UndeclaredStatusError extends Error {
  readonly routeId: string;
  readonly status: number;
  readonly declared: readonly number[];
  constructor(routeId: string, status: number, declared: readonly number[]) {
    super(
      `treaty (unit-local): handler for "${routeId}" produced status ${status}, ` +
        `which the contract never declared (declared: ${declared.join(", ") || "none"}). ` +
        `Undeclared status is a contract error — declare it in the route response union.`,
    );
    this.name = "UndeclaredStatusError";
    this.routeId = routeId;
    this.status = status;
    this.declared = declared;
  }
}

/**
 * UNIT-LOCAL DIRECT mode — a generated in-process dispatcher, NO HTTP
 * transport at all: the Treaty client hands each call to the dispatcher,
 * which runs the handler in THIS process and status-splits the result by
 * the SAME contract machinery as the remote modes. Fast but NOT runtime
 * conformance; results must be labeled unit-local.
 */
export function unitTreatyDirect<Api extends Record<string, AnyRouteContract> = Record<string, AnyRouteContract>>(
  opts: UnitDirectTreatyOptions,
): {
  __mode: "unit-local (direct dispatcher, NOT runtime conformance)";
  close: () => void;
  api: TreatyClient<Api>;
} {
  const declaredOf = (routeId: string): readonly number[] =>
    Object.keys(opts.routes[routeId]?.responses ?? {}).map(Number);

  const dispatch = async (req: DispatchRequest): Promise<DispatchOutcome> => {
    const route = opts.routes[req.routeId];
    if (!route) {
      throw new Error(`treaty (unit-local): unknown route id "${req.routeId}" (not in declared routes)`);
    }
    if (route.method.toUpperCase() !== req.method) {
      throw new Error(
        `treaty (unit-local): method "${req.method}" is not allowed on route "${req.routeId}" ` +
          `(declared method: "${route.method}")`,
      );
    }
    const params: Record<string, string> = {};
    for (const seg of route.path.split("/").filter(Boolean)) {
      if (seg.startsWith(":")) {
        const name = seg.slice(1);
        const idx = route.path.split("/").filter(Boolean).indexOf(seg);
        const actual = req.path.split("/").filter(Boolean)[idx] ?? "";
        params[name] = decodeURIComponent(actual);
      }
    }
    const headers = Object.fromEntries(Object.entries(req.headers ?? {}).map(([k, v]) => [k.toLowerCase(), v]));
    const out = await route.handle({
      params,
      query: req.query ?? {},
      headers,
      body: req.body,
      json: () => req.body,
      native: { timer: { delay: (ms: number) => Bun.sleep(ms).then(() => ms) } },
    });
    const asRecord = out as Record<string, unknown> | null | undefined;
    let status: number;
    let value: unknown;
    if (asRecord && typeof asRecord === "object" && asRecord.__problem === true) {
      status = Number(asRecord.status ?? 500);
      value = asRecord;
    } else if (asRecord && typeof asRecord === "object" && asRecord.__ok === true) {
      status = Number(asRecord.status ?? 200);
      value = asRecord.value ?? null;
    } else {
      status = 200;
      value = out ?? null;
    }
    const declared = declaredOf(req.routeId);
    if (!declared.includes(status)) {
      throw new UndeclaredStatusError(req.routeId, status, declared);
    }
    return { kind: "response", status, bodyText: JSON.stringify(value ?? null) };
  };

  const contract = Object.fromEntries(
    Object.entries(opts.routes).map(([id, r]) => [id, { path: r.path, method: r.method }]),
  );
  const api = treaty<Api>({ baseUrl: "unit-local://direct", contract, dispatchImpl: dispatch });
  return {
    __mode: "unit-local (direct dispatcher, NOT runtime conformance)" as const,
    close: () => {},
    api,
  };
}

// ---------------------------------------------------------------- unit-local (loopback transport)

export interface UnitTreatyOptions {
  /** app route table to expose; handlers run in THIS process */
  routes: Record<string, { path: string; method: string; handle: (ctx: unknown) => Promise<unknown> | unknown }>;
  policies?: Record<string, (req: unknown) => Promise<unknown>>;
}

/**
 * UNIT-LOCAL mode — no native runtime involved. Fast but NOT runtime
 * conformance; results must be labeled unit-local.
 */
export function unitTreaty<Api extends Record<string, AnyRouteContract> = Record<string, AnyRouteContract>>(
  opts: UnitTreatyOptions,
): {
  __mode: "unit-local (NOT runtime conformance)";
  close: () => void;
  api: TreatyClient<Api>;
} {
  const server = Bun.serve({
    port: 0,
    fetch: async (req) => {
      const url = new URL(req.url);
      for (const [, route] of Object.entries(opts.routes)) {
        const pattern = new RegExp(
          "^" + route.path.replace(/:[A-Za-z]+/g, "([^/]+)") + "$",
        );
        const m = url.pathname.match(pattern);
        if (m && req.method === route.method) {
          const paramNames = [...route.path.matchAll(/:([A-Za-z]+)/g)].map((x) => x[1]);
          const params: Record<string, string> = {};
          paramNames.forEach((p, i) => (params[p] = m[i + 1]));
          const query = Object.fromEntries(url.searchParams.entries());
          const headers = Object.fromEntries(req.headers.entries());
          let body: unknown = undefined;
          if (route.method !== "GET" && route.method !== "HEAD") {
            const text = await req.text();
            try {
              body = text ? JSON.parse(text) : undefined;
            } catch {
              return new Response("malformed", { status: 422 });
            }
          }
          try {
            const out = await route.handle({ params, query, headers, body, json: () => body, native: { timer: { delay: (ms: number) => Bun.sleep(ms).then(() => ms) } } });
            const asRecord = out as Record<string, unknown> | null | undefined;
            if (asRecord && typeof asRecord === "object" && asRecord.__problem === true) {
              return Response.json(asRecord, { status: Number(asRecord.status ?? 500) });
            }
            if (asRecord && typeof asRecord === "object" && asRecord.__ok === true) {
              return Response.json(asRecord.value ?? null, { status: Number(asRecord.status ?? 200) });
            }
            if (typeof out === "string") return new Response(out, { status: 200 });
            return Response.json(out ?? null, { status: 200 });
          } catch {
            return new Response("internal", { status: 500 });
          }
        }
      }
      return new Response("not found", { status: 404 });
    },
  });
  const contract = Object.fromEntries(
    Object.entries(opts.routes).map(([id, r]) => [id, { path: r.path, method: r.method }]),
  );
  const base = `http://localhost:${server.port}`;
  const client = treaty<Api>({ baseUrl: base, contract });
  return {
    __mode: "unit-local (NOT runtime conformance)" as const,
    close: () => server.stop(true),
    api: client,
  };
}

// ---------------------------------------------------------------- remote

/** Options for a remote HTTP Treaty client. */
export interface RemoteTreatyOptions {
  baseUrl: string;
  contract: Record<string, { path: string; method: string }>;
  /** Inject a fetch implementation for tests; defaults to global fetch. */
  fetchImpl?: TreatyFetch;
}

/**
 * REMOTE mode — a thin adapter around the public Treaty HTTP transport.
 * The returned client is the same type/contract surface used by the
 * runtime-local adapter; no server/compiler code is imported.
 */
export function remoteTreaty<Api extends Record<string, AnyRouteContract> = Record<string, AnyRouteContract>>(
  opts: RemoteTreatyOptions,
): { __mode: "remote"; api: TreatyClient<Api> } {
  return {
    __mode: "remote" as const,
    api: treaty<Api>({ baseUrl: opts.baseUrl, contract: opts.contract, fetchImpl: opts.fetchImpl }),
  };
}

// ---------------------------------------------------------------- runtime-local

export interface RuntimeContractInfo {
  readonly path: string;
  readonly method: string;
}

/** Load the route table emitted in a published build's contract.json. */
export function contractFromBuild(dist: string): Record<string, RuntimeContractInfo> {
  const { readFileSync } = require("node:fs") as typeof import("node:fs");
  const { join } = require("node:path") as typeof import("node:path");
  const raw = JSON.parse(readFileSync(join(dist, "contract.json"), "utf8")) as {
    routes: Record<string, RuntimeContractInfo>;
  };
  return Object.fromEntries(Object.entries(raw.routes).map(([id, r]) => [id, { path: r.path, method: r.method }]));
}

export interface RuntimeTreatyOptions {
  packPath: string;
  qRuntimeBin?: string;
  port?: number;
  serviceProfile?: string;
  drainTimeoutMs?: number;
  /**
   * Bounded wait for the runtime's ready identity + accepting listener
   * (default 10_000), measured on a monotonic clock and enforced at the
   * success boundary too. Expiry kills the child before rejecting — a
   * failed start never leaves an orphan runtime behind. This is the
   * startup budget only: cleanup after a failed start can add up to
   * drainTimeoutMs more (SIGTERM grace before SIGKILL).
   */
  startupTimeoutMs?: number;
  /**
   * #1424: pass VELQU_FETCH_EGRESS=test-loopback to the spawned runtime
   * so pack routes that fetch a local mock origin (e.g. the proof app's
   * upstream module) are allowed by the serving fetch policy. Without
   * this, serving denies loopback egress by default (ADR-0033 deny).
   */
  fetchEgress?: "deny" | "test-loopback";
}

export interface RuntimeReadyInfo {
  appId?: string;
  routes?: number;
  serviceProfile?: string;
  engine?: string;
  startupMs?: number;
}

export interface RuntimeTreatyHandle<Api extends Record<string, AnyRouteContract>> {
  api: TreatyClient<Api>;
  port: number;
  ready: RuntimeReadyInfo | null;
  close: () => Promise<number>;
  __mode: "runtime-local";
}

/** RUNTIME-LOCAL mode — the actual Rust host + QuickJS worker over HTTP. */
export async function runtimeTreaty<Api extends Record<string, AnyRouteContract> = Record<string, AnyRouteContract>>(
  opts: RuntimeTreatyOptions,
  contract?: Record<string, RuntimeContractInfo>,
): Promise<RuntimeTreatyHandle<Api>> {
  const { resolve, dirname } = require("node:path") as typeof import("node:path");
  const { existsSync } = require("node:fs") as typeof import("node:fs");
  const packRoot = resolve(opts.packPath);
  const projectRoot = resolve(dirname(packRoot), "..", "..", "..");
  // The helper is commonly called from a package/conformance cwd rather than
  // the repository root. Search from the pack's checkout before cwd, while
  // still honoring the explicit env/option overrides.
  const packCandidates = [
    resolve(dirname(packRoot), "..", "..", "target/release/velqu-runtime"),
    resolve(dirname(packRoot), "..", "..", "target/debug/velqu-runtime"),
    resolve(projectRoot, "target/release/velqu-runtime"),
    resolve(projectRoot, "target/debug/velqu-runtime"),
  ];
  const candidates = [
    opts.qRuntimeBin,
    process.env.VELQU_RUNTIME,
    resolve("./target/release/velqu-runtime"),
    resolve("./target/debug/velqu-runtime"),
    resolve(process.cwd(), "target/release/velqu-runtime"),
    resolve(process.cwd(), "target/debug/velqu-runtime"),
    ...packCandidates,
  ].filter(Boolean);
  const bin = candidates.find((p) => existsSync(p!));
  if (!bin) throw new Error(`runtimeTreaty: velqu-runtime binary not found (looked in: ${candidates.join(", ")})`);
  const port = opts.port ?? freePort();
  const resolvedContract = contract ?? contractFromBuild(dirname(packRoot));
  const args = [bin, "--pack", opts.packPath, "--port", String(port)];
  if (opts.serviceProfile) args.push("--service-profile", opts.serviceProfile);
  const childEnv = { ...process.env } as Record<string, string | undefined>;
  if (opts.fetchEgress) childEnv.VELQU_FETCH_EGRESS = opts.fetchEgress;
  const proc = Bun.spawn(args, { stdout: "pipe", stderr: "pipe", env: childEnv });
  let ready: RuntimeReadyInfo | null = null;
  let startupError: string | null = null;
  // Bounded diagnostic tail so a failed start reports why, without
  // retaining unbounded child output. Raw child text is sanitized
  // before it can reach a caller exception (secret-shaped values are
  // redacted, control characters stripped, length capped).
  let diagnostics = "";
  const sanitize = (text: string): string =>
    text
      .replace(/[\u0000-\u001f\u007f]/g, " ")
      .replace(/\b(password|passwd|secret|token|api[_-]?key|authorization)\b(\s*[:=]\s*)\S+/gi, "$1$2[redacted]")
      .replace(/\bBearer\s+\S+/g, "Bearer [redacted]")
      .replace(/(\b[a-z][a-z0-9+.-]*:\/\/)[^/@\s]+@/gi, "$1[redacted]@");
  // A ready identity is accepted only as a validated TOP-LEVEL record:
  // event exactly "ready", typed identity fields, and — when the caller
  // requested one — the exact service profile. A nested ready-shaped
  // object inside an unrelated log line, a wrong-profile record, or a
  // mistyped field never sets readiness; the genuine line must arrive.
  const acceptLine = (line: string) => {
    if (!line.includes('"event":"ready"') && !line.includes('"event": "ready"')) return;
    let parsed: unknown;
    try {
      parsed = JSON.parse(line);
    } catch {
      return; // not a ready identity; keep waiting
    }
    if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) return;
    const rec = parsed as Record<string, unknown>;
    if (rec.event !== "ready") return;
    // Startup rejections also emit an "event":"ready" line with
    // ok:false (stderr) before exiting 2 — that is a failed
    // start, never a readiness identity.
    if (rec.ok === false) {
      startupError ??=
        typeof rec.error === "string" && rec.error
          ? sanitize(rec.error).slice(0, 512)
          : "startup rejected";
      return;
    }
    if (rec.ok !== undefined && rec.ok !== true) return;
    if (typeof rec.appId !== "string" || rec.appId.length === 0) return;
    if (typeof rec.routes !== "number" || !Number.isInteger(rec.routes) || rec.routes < 0) return;
    if (typeof rec.serviceProfile !== "string" || rec.serviceProfile.length === 0) return;
    if (opts.serviceProfile !== undefined && rec.serviceProfile !== opts.serviceProfile) return;
    if (rec.engine !== undefined && typeof rec.engine !== "string") return;
    if (
      rec.startupMs !== undefined &&
      (typeof rec.startupMs !== "number" || !Number.isFinite(rec.startupMs) || rec.startupMs < 0)
    ) return;
    ready ??= {
      appId: rec.appId,
      routes: rec.routes,
      serviceProfile: rec.serviceProfile,
      ...(typeof rec.engine === "string" ? { engine: rec.engine } : {}),
      ...(typeof rec.startupMs === "number" ? { startupMs: rec.startupMs } : {}),
    };
  };
  const MAX_PENDING_LINE = 65_536;
  const consume = async (stream: ReadableStream<Uint8Array>) => {
    const reader = stream.getReader();
    const decoder = new TextDecoder();
    let buffer = "";
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      buffer += decoder.decode(value, { stream: true });
      let idx: number;
      while ((idx = buffer.indexOf("\n")) >= 0) {
        const line = buffer.slice(0, idx).trim();
        buffer = buffer.slice(idx + 1);
        if (!line) continue;
        diagnostics = (diagnostics + sanitize(line) + "\n").slice(-4096);
        acceptLine(line);
      }
      // Bound incomplete lines too: a child spewing newline-free output
      // must not grow the pending buffer until the startup timeout.
      // Keep only a bounded tail (an over-long line can never be a
      // valid ready identity, which is far below this cap).
      if (buffer.length > MAX_PENDING_LINE) buffer = buffer.slice(-4096);
    }
    const tail = buffer.trim();
    if (tail) {
      diagnostics = (diagnostics + sanitize(tail) + "\n").slice(-4096);
      acceptLine(tail);
    }
  };
  // The runtime writes the readiness identity to stdout and diagnostics to
  // stderr. Consume both bounded pipes so either stream can never deadlock.
  const consumed = Promise.all([
    consume(proc.stdout as ReadableStream<Uint8Array>),
    consume(proc.stderr as ReadableStream<Uint8Array>),
  ]).catch(() => {});

  let closePromise: Promise<number> | null = null;
  const close = (): Promise<number> => {
    // Idempotent: a finally-block close after an explicit close (or a
    // startup-failure cleanup) must not signal a reaped pid again.
    closePromise ??= (async () => {
      try { proc.kill("SIGTERM"); } catch { /* already gone */ }
      const timer = setTimeout(() => {
        try { proc.kill("SIGKILL"); } catch { /* already gone */ }
      }, opts.drainTimeoutMs ?? 5_000);
      const code = await proc.exited;
      clearTimeout(timer);
      return code;
    })();
    return closePromise;
  };

  // Readiness is the parsed ready identity AND an accepting listener.
  // The runtime binds its listener before the (detached) ready line is
  // emitted, so a successful TCP connect alone races the identity:
  // callers asserting `ready` immediately after resolve flaked whenever
  // the line lagged the bind. Poll both under one bounded deadline;
  // a child that exits first, or a deadline expiry, kills/reaps the
  // child before rejecting so no orphan runtime survives a failed start.
  const startupTimeoutMs = opts.startupTimeoutMs ?? 10_000;
  // Monotonic deadline: wall-clock steps must not extend or shorten it.
  const deadline = performance.now() + startupTimeoutMs;
  let exitedCode: number | null = null;
  void proc.exited.then((code) => { exitedCode = code; });
  const childExit = (): number | null => exitedCode ?? proc.exitCode;
  // Exit and pipe drains race: when the child is gone, give the pipes a
  // bounded chance to deliver their final lines (rejection record,
  // diagnostics) before composing the error. Bounded, so a pipe held
  // open by a grandchild cannot stall the failure path.
  const drainPipesBounded = async () => {
    await Promise.race([consumed, Bun.sleep(250)]);
  };
  const failIfTerminal = async (): Promise<void> => {
    if (startupError !== null) {
      throw new Error(`velqu-runtime startup rejected: ${startupError}`);
    }
    const code = childExit();
    if (code !== null) {
      await drainPipesBounded();
      if (startupError !== null) {
        throw new Error(`velqu-runtime startup rejected: ${startupError}`);
      }
      throw new Error(
        `velqu-runtime exited (${code}) before readiness${diagnostics ? `: ${diagnostics.trim()}` : ""}`,
      );
    }
  };
  const failIfPastDeadline = (): void => {
    if (performance.now() >= deadline) {
      throw new Error(
        `velqu-runtime did not become ready within ${startupTimeoutMs}ms${diagnostics ? `: ${diagnostics.trim()}` : ""}`,
      );
    }
  };
  try {
    for (;;) {
      await failIfTerminal();
      failIfPastDeadline();
      if (ready !== null) {
        // Bound the probe by the remaining startup budget: a delayed
        // connect (or an event-loop stall at the boundary) must not
        // produce success after the deadline. A probe that lands late
        // is closed, never held.
        const remaining = deadline - performance.now();
        let probe: ReturnType<typeof Bun.connect> | null = Bun.connect({
          hostname: "127.0.0.1",
          port,
          socket: { data() {}, open() {} },
        });
        void probe.then(
          (c) => { if (probe === null) { c.end?.(); c.terminate?.(); } },
          () => {},
        );
        const outcome = await Promise.race([
          probe.then(() => "connected" as const, () => "refused" as const),
          Bun.sleep(Math.max(0, remaining)).then(() => "deadline" as const),
        ]);
        if (outcome === "connected") {
          const c = await probe;
          c.end?.(); c.terminate?.();
          // Recheck terminal state and deadline at the success
          // boundary: an exit/rejection observed during the probe, or
          // a deadline crossed while it ran, is a failed start.
          await failIfTerminal();
          failIfPastDeadline();
          break;
        }
        probe = null; // late landing closes itself via the handler above
        if (outcome === "deadline") failIfPastDeadline();
        // "refused": listener not accepting yet; keep polling.
      }
      await Bun.sleep(Math.min(5, Math.max(0, deadline - performance.now())));
    }
  } catch (err) {
    await close();
    throw err;
  }
  const client = treaty<Api>({ baseUrl: `http://127.0.0.1:${port}`, contract: resolvedContract });
  return {
    __mode: "runtime-local",
    api: client,
    port,
    get ready() { return ready; },
    close,
  };
}

function freePort(): number {
  const l = Bun.listen({ hostname: "127.0.0.1", port: 0, socket: { data() {}, open() {} } });
  const port = l.port;
  l.stop(true);
  return port;
}
