/**
 * Packet 3B semantic oracle: one fixture, every projection must agree.
 * missing = key absent (optional only); undefined = TS-only, not JSON;
 * null = explicit JSON value (nullable only, required key present).
 */
import { describe, it, expect } from "bun:test";
import { s } from "../../schema/src/index";
import { tsTypeOfIr, openapiFor } from "./emit";

const fixture = s.object({
  name: s.string(),
  nickname: s.optional(s.string()),
  bio: s.nullable(s.string()),
  profile: s.object({ city: s.string(), zip: s.optional(s.string()) }),
});
const ir = fixture as unknown as Record<string, unknown>;

describe("contract parity oracle (3B)", () => {
  it("IR required excludes optional, includes nullable", () => {
    expect(ir.required).toEqual(["name", "bio", "profile"]);
    const profile = (ir.properties as Record<string, Record<string, unknown>>).profile;
    expect(profile.required).toEqual(["city"]);
  });
  it("generated d.ts type agrees: nickname? bio string|null", () => {
    const ts = tsTypeOfIr(ir);
    expect(ts).toContain("name: string");
    expect(ts).toContain("nickname?: string");
    expect(ts).toContain("bio: string | null");
    expect(ts).toContain("zip?: string");
  });
  it("OpenAPI agrees: required list + nullable is outer anyOf with null", () => {
    const body = openapiBody(ir);
    expect(body.required).toEqual(["name", "bio", "profile"]);
    const props = body.properties as Record<string, Record<string, unknown>>;
    expect(props.bio).toEqual({ anyOf: [{ type: "string" }, { type: "null" }] });
    expect(props.nickname.type).toBe("string");
  });
});

type JsonSchema = Record<string, unknown>;

function openapiBody(bodyIr: Record<string, unknown>): JsonSchema {
  const app = { appId: "t", routes: [{ id: "r", path: "/x", method: "POST", bodyIr, responses: { 200: { ir: bodyIr } } }], policies: [] } as never;
  const oa = openapiFor(app) as { components: { schemas: Record<string, JsonSchema> } };
  // Round-trip through JSON: assertions below are on the serialized form.
  return JSON.parse(JSON.stringify(oa.components.schemas["r.body"])) as JsonSchema;
}

/** Minimal JSON-Schema acceptance for the shapes this emitter produces. */
function accepts(schema: JsonSchema, value: unknown): boolean {
  if (Array.isArray(schema.anyOf)) return schema.anyOf.some((m) => accepts(m as JsonSchema, value));
  if (Array.isArray(schema.oneOf)) return schema.oneOf.filter((m) => accepts(m as JsonSchema, value)).length === 1;
  if (Array.isArray(schema.enum) && !schema.enum.includes(value)) return false;
  switch (schema.type) {
    case undefined: return true;
    case "null": return value === null;
    case "string": return typeof value === "string";
    case "integer": return typeof value === "number" && Number.isInteger(value);
    case "number": return typeof value === "number";
    case "boolean": return typeof value === "boolean";
    case "array": return Array.isArray(value);
    case "object": {
      if (typeof value !== "object" || value === null || Array.isArray(value)) return false;
      const obj = value as Record<string, unknown>;
      const props = (schema.properties ?? {}) as Record<string, JsonSchema>;
      for (const key of (schema.required ?? []) as string[]) if (!(key in obj)) return false;
      for (const [key, v] of Object.entries(obj)) {
        if (!(key in props)) return schema.additionalProperties !== false;
        if (!accepts(props[key], v)) return false;
      }
      return true;
    }
    default: return false;
  }
}

describe("nullable OpenAPI acceptance (Dot87)", () => {
  const body = openapiBody(s.object({
    role: s.nullable(s.enum(["admin", "user"])),
    tag: s.nullable(s.literal("v1")),
    id: s.nullable(s.union([s.string(), s.integer()])),
    nick: s.optional(s.string()),
    note: s.optional(s.nullable(s.string())),
  }) as unknown as Record<string, unknown>);
  const props = body.properties as Record<string, JsonSchema>;

  it("nullable enum/literal/union accept null and inner values", () => {
    for (const key of ["role", "tag", "id"]) expect(accepts(props[key], null)).toBe(true);
    expect(accepts(props.role, "admin")).toBe(true);
    expect(accepts(props.tag, "v1")).toBe(true);
    expect(accepts(props.id, "abc")).toBe(true);
    expect(accepts(props.id, 7)).toBe(true);
  });
  it("nullable enum/literal/union reject unrelated values", () => {
    expect(accepts(props.role, "root")).toBe(false);
    expect(accepts(props.role, 1)).toBe(false);
    expect(accepts(props.tag, "v2")).toBe(false);
    expect(accepts(props.tag, true)).toBe(false);
    expect(accepts(props.id, true)).toBe(false);
    expect(accepts(props.id, 1.5)).toBe(false);
    expect(accepts(props.id, {})).toBe(false);
  });
  it("serialized: required nullable key present-as-null ok, missing rejected; optional missing ok, present-null rejected", () => {
    const full = { role: null, tag: null, id: null };
    expect(accepts(body, JSON.parse(JSON.stringify(full)))).toBe(true);
    expect(accepts(body, { tag: null, id: null })).toBe(false);
    expect(accepts(body, { ...full, nick: null })).toBe(false);
    expect(accepts(body, { ...full, note: null })).toBe(true);
    expect(accepts(body, { ...full, note: "hi" })).toBe(true);
  });
});
