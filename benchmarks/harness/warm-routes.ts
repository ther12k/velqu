/**
 * Canonical warm-load route contract, shared by every candidate.
 *
 * Goodput requires the expected status AND the expected payload for the
 * route — a well-formed but wrong body (e.g. `{"ok":false}` on C2, or any
 * nonempty text on C1) is a validationError, never goodput. JSON payloads
 * are compared semantically (parsed deep equality, no extra keys) so the
 * contract is equivalent across candidates regardless of key order or
 * whitespace; the text payload is compared exactly.
 */

export interface WarmRoute {
  id: string;
  path: string;
  expectedStatus: number;
  expectedBody: string;
  validateBody: (body: Uint8Array) => boolean;
}

function deepEqual(a: unknown, b: unknown): boolean {
  if (Object.is(a, b)) return true;
  if (typeof a !== "object" || typeof b !== "object" || a === null || b === null) return false;
  if (Array.isArray(a) !== Array.isArray(b)) return false;
  const aKeys = Object.keys(a as Record<string, unknown>);
  const bKeys = Object.keys(b as Record<string, unknown>);
  if (aKeys.length !== bKeys.length) return false;
  return aKeys.every((key) =>
    Object.prototype.hasOwnProperty.call(b, key)
    && deepEqual((a as Record<string, unknown>)[key], (b as Record<string, unknown>)[key]));
}

function jsonRoute(id: string, path: string, expected: unknown): WarmRoute {
  return {
    id,
    path,
    expectedStatus: 200,
    expectedBody: JSON.stringify(expected),
    validateBody: (body) => {
      try {
        return deepEqual(JSON.parse(new TextDecoder().decode(body)), expected);
      } catch {
        return false;
      }
    },
  };
}

function textRoute(id: string, path: string, expected: string): WarmRoute {
  const expectedBytes = new TextEncoder().encode(expected);
  return {
    id,
    path,
    expectedStatus: 200,
    expectedBody: expected,
    validateBody: (body) =>
      body.length === expectedBytes.length && body.every((byte, i) => byte === expectedBytes[i]),
  };
}

export const WARM_ROUTES: WarmRoute[] = [
  jsonRoute("C0", "/health/live", { status: "ok" }),
  textRoute("C1", "/js-text", "plain"),
  jsonRoute("C2", "/js-json", { ok: true }),
  jsonRoute("C3", "/hello/Rafi", { message: "Hello Rafi" }),
];
