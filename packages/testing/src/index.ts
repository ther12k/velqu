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
  /** Advertised listener `host:port`; port verified against the spawn. */
  addr?: string;
  /** Pack contract hash; verified against the pack that was spawned.
   * Empty for legacy/nonnumeric packs, which never declare one. */
  contractHash?: string;
  /** Verified integrity digests of the spawned pack artifact. */
  bundleSha256?: string;
  routesSha256?: string;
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
  const { existsSync, readFileSync } = require("node:fs") as typeof import("node:fs");
  // Durations come from caller config, which can be malformed: a NaN or
  // Infinity deadline never expires, so the no-ready child would sit in
  // the poll loop forever and cleanup would never run. Validate both
  // budgets as finite supported values BEFORE spawning anything.
  const validateDuration = (name: string, value: number | undefined, fallback: number): number => {
    const v = value ?? fallback;
    if (typeof v !== "number" || !Number.isFinite(v) || v <= 0 || v > 2_147_483_647) {
      throw new Error(
        `runtimeTreaty: ${name} must be a finite duration in (0, 2147483647]ms, got ${String(value)}`,
      );
    }
    return v;
  };
  const startupTimeoutMs = validateDuration("startupTimeoutMs", opts.startupTimeoutMs, 10_000);
  const drainTimeoutMs = validateDuration("drainTimeoutMs", opts.drainTimeoutMs, 5_000);
  const packRoot = resolve(opts.packPath);
  // Expected ready identity, derived from the pack being spawned: the
  // ready line must prove it is THIS pack (appId + route count + the
  // verified integrity digests), not merely a correctly shaped record
  // for some other app that happens to share the requested profile.
  // contractHash is part of the identity only when the pack declares
  // one: QPack defaults it and the runtime verifier checks it only
  // when non-empty (only numeric packs must declare it), so requiring
  // it here would narrow the supported pack family and make legacy
  // packs unstartable. The integrity digests are required pack fields
  // the runtime verifies against the artifact bytes, so they are the
  // stable identity for every pack family. Fail closed before
  // spawning when the pack identity cannot be established.
  const expectedIdentity = ((): {
    appId: string; contractHash: string; routes: number;
    bundleSha256: string; routesSha256: string;
  } => {
    let parsed: unknown;
    try {
      parsed = JSON.parse(readFileSync(packRoot, "utf8"));
    } catch {
      throw new Error(`runtimeTreaty: cannot read pack identity from ${opts.packPath} (not a JSON pack)`);
    }
    if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) {
      throw new Error(
        `runtimeTreaty: pack at ${opts.packPath} is not a JSON object; cannot establish pack identity`,
      );
    }
    const pack = parsed as Record<string, unknown>;
    const integrity = pack.integrity;
    const integrityRec =
      typeof integrity === "object" && integrity !== null && !Array.isArray(integrity)
        ? (integrity as Record<string, unknown>)
        : null;
    if (
      typeof pack.appId !== "string" || pack.appId.length === 0 ||
      (pack.contractHash !== undefined && typeof pack.contractHash !== "string") ||
      !Array.isArray(pack.routes) ||
      integrityRec === null ||
      typeof integrityRec.bundleSha256 !== "string" || integrityRec.bundleSha256.length === 0 ||
      typeof integrityRec.routesSha256 !== "string" || integrityRec.routesSha256.length === 0
    ) {
      throw new Error(
        `runtimeTreaty: pack at ${opts.packPath} lacks appId/routes/integrity identity fields`,
      );
    }
    return {
      appId: pack.appId,
      contractHash: pack.contractHash ?? "",
      routes: pack.routes.length,
      bundleSha256: integrityRec.bundleSha256,
      routesSha256: integrityRec.routesSha256,
    };
  })();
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
  const SENSITIVE_KEY = /password|passwd|secret|token|api[_-]?key|authorization|cookie/i;
  const redactStructured = (value: unknown): unknown => {
    if (Array.isArray(value)) return value.map(redactStructured);
    if (typeof value === "object" && value !== null) {
      return Object.fromEntries(
        Object.entries(value as Record<string, unknown>).map(([k, v]) => [
          k,
          SENSITIVE_KEY.test(k) ? "[redacted]" : redactStructured(v),
        ]),
      );
    }
    return value;
  };
  const sanitize = (text: string): string => {
    // Structured child logs first: walk parsed JSON and redact by key,
    // so quoted credential fields ("token":"...") cannot slip past a
    // key=value regex into a caller exception.
    const trimmed = text.trim();
    if (trimmed.startsWith("{") || trimmed.startsWith("[")) {
      try {
        text = JSON.stringify(redactStructured(JSON.parse(trimmed)));
      } catch { /* not JSON; fall through to the text patterns */ }
    }
    return text
      .replace(/[\u0000-\u001f\u007f]/g, " ")
      .replace(/(["'](?:password|passwd|secret|token|api[_-]?key|authorization|cookie)["']\s*:\s*")[^"]*(")/gi, "$1[redacted]$2")
      .replace(/(["'](?:password|passwd|secret|token|api[_-]?key|authorization|cookie)["']\s*:\s*')[^']*(')/gi, "$1[redacted]$2")
      .replace(/\b(password|passwd|secret|token|api[_-]?key|authorization|cookie)\b(\s*[:=]\s*)\S+/gi, "$1$2[redacted]")
      .replace(/\bBearer\s+\S+/g, "Bearer [redacted]")
      .replace(/(\b[a-z][a-z0-9+.-]*:\/\/)[^/@\s]+@/gi, "$1[redacted]@");
  };
  // A ready identity is accepted only as a validated TOP-LEVEL record
  // on STDOUT (the runtime's authoritative success channel; stderr
  // carries diagnostics and ok:false rejections) that proves ownership
  // of the advertised listener: addr port exactly the spawned port,
  // appId/contractHash/integrity-digests/routes exactly the pack
  // that was spawned, and —
  // when the caller requested one — the exact service profile. A
  // nested ready-shaped object, a wrong-profile record, a mistyped
  // field, or a correctly typed record for a DIFFERENT app/pack (or a
  // different port, e.g. an unrelated listener that won the port race)
  // never sets readiness; the genuine line must arrive.
  const acceptLine = (line: string, stream: "stdout" | "stderr") => {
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
    // start, never a readiness identity. Rejection records stay
    // separate from success identity on either stream.
    if (rec.ok === false) {
      startupError ??=
        typeof rec.error === "string" && rec.error
          ? sanitize(rec.error).slice(0, 512)
          : "startup rejected";
      return;
    }
    if (stream !== "stdout") return;
    if (rec.ok !== undefined && rec.ok !== true) return;
    if (rec.appId !== expectedIdentity.appId) return;
    // Exact match, including the empty hash a legacy pack emits; the
    // integrity digests below are what bind the line to this artifact.
    if (rec.contractHash !== expectedIdentity.contractHash) return;
    if (rec.bundleSha256 !== expectedIdentity.bundleSha256) return;
    if (rec.routesSha256 !== expectedIdentity.routesSha256) return;
    if (rec.routes !== expectedIdentity.routes) return;
    if (typeof rec.addr !== "string") return;
    const addrMatch = /^([^\s]+):(\d{1,5})$/.exec(rec.addr);
    if (!addrMatch || Number(addrMatch[2]) !== port) return;
    if (typeof rec.serviceProfile !== "string" || rec.serviceProfile.length === 0) return;
    if (opts.serviceProfile !== undefined && rec.serviceProfile !== opts.serviceProfile) return;
    if (rec.engine !== undefined && typeof rec.engine !== "string") return;
    if (
      rec.startupMs !== undefined &&
      (typeof rec.startupMs !== "number" || !Number.isFinite(rec.startupMs) || rec.startupMs < 0)
    ) return;
    ready ??= {
      appId: expectedIdentity.appId,
      routes: expectedIdentity.routes,
      serviceProfile: rec.serviceProfile,
      addr: rec.addr,
      contractHash: expectedIdentity.contractHash,
      bundleSha256: expectedIdentity.bundleSha256,
      routesSha256: expectedIdentity.routesSha256,
      ...(typeof rec.engine === "string" ? { engine: rec.engine } : {}),
      ...(typeof rec.startupMs === "number" ? { startupMs: rec.startupMs } : {}),
    };
  };
  const MAX_PENDING_LINE = 65_536;
  const consume = (stream: ReadableStream<Uint8Array>, kind: "stdout" | "stderr") => {
    const reader = stream.getReader();
    const done = (async () => {
      const decoder = new TextDecoder();
      let buffer = "";
      // An oversized frame is discarded THROUGH its terminating
      // newline: keeping a bounded tail would let a truncated fragment
      // (e.g. padding followed by a ready-shaped suffix) be mistaken
      // for a complete record. While discarding, nothing is retained.
      let discardingOversized = false;
      for (;;) {
        const { done: eof, value } = await reader.read();
        if (eof) break;
        buffer += decoder.decode(value, { stream: true });
        for (;;) {
          const idx = buffer.indexOf("\n");
          if (discardingOversized) {
            if (idx < 0) { buffer = ""; break; }
            buffer = buffer.slice(idx + 1);
            discardingOversized = false;
            continue;
          }
          if (idx < 0) {
            if (buffer.length > MAX_PENDING_LINE) {
              discardingOversized = true;
              buffer = "";
              diagnostics = (diagnostics + "[oversized line discarded]\n").slice(-4096);
            }
            break;
          }
          const rawLine = buffer.slice(0, idx);
          buffer = buffer.slice(idx + 1);
          if (rawLine.length > MAX_PENDING_LINE) {
            diagnostics = (diagnostics + "[oversized line discarded]\n").slice(-4096);
            continue;
          }
          const line = rawLine.trim();
          if (!line) continue;
          diagnostics = (diagnostics + sanitize(line) + "\n").slice(-4096);
          acceptLine(line, kind);
        }
      }
      if (!discardingOversized) {
        const tail = buffer.trim();
        if (tail && tail.length <= MAX_PENDING_LINE) {
          diagnostics = (diagnostics + sanitize(tail) + "\n").slice(-4096);
          acceptLine(tail, kind);
        }
      }
    })().catch(() => {});
    return {
      done,
      // Cancel an inherited pipe reader (e.g. held open by a
      // grandchild) so a bounded drain actually releases it instead
      // of leaving the reader pending past the failure path.
      cancel: () => reader.cancel().catch(() => {}),
    };
  };
  // The runtime writes the readiness identity to stdout and diagnostics to
  // stderr. Consume both bounded pipes so either stream can never deadlock.
  const stdoutConsumer = consume(proc.stdout as ReadableStream<Uint8Array>, "stdout");
  const stderrConsumer = consume(proc.stderr as ReadableStream<Uint8Array>, "stderr");
  const consumed = Promise.all([stdoutConsumer.done, stderrConsumer.done]).then(() => {});
  const cancelReaders = async () => {
    await Promise.all([stdoutConsumer.cancel(), stderrConsumer.cancel()]);
    await consumed;
  };

  let closePromise: Promise<number> | null = null;
  const close = (): Promise<number> => {
    // Idempotent: a finally-block close after an explicit close (or a
    // startup-failure cleanup) must not signal a reaped pid again.
    closePromise ??= (async () => {
      try { proc.kill("SIGTERM"); } catch { /* already gone */ }
      const timer = setTimeout(() => {
        try { proc.kill("SIGKILL"); } catch { /* already gone */ }
      }, drainTimeoutMs);
      const code = await proc.exited;
      clearTimeout(timer);
      // Release pipe readers even if a grandchild inherited them;
      // bounded so close() itself can never hang on a held pipe.
      await Promise.race([cancelReaders(), Bun.sleep(250)]);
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
    const drained = await Promise.race([
      consumed.then(() => true),
      Bun.sleep(250).then(() => false),
    ]);
    // Final drain expired (pipe held by a grandchild): cancel the
    // readers instead of leaving them pending past the failure path.
    if (!drained) await Promise.race([cancelReaders(), Bun.sleep(250)]);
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
