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
  it("OpenAPI agrees: required list + nullable type includes null", () => {
    const app = { appId: "t", routes: [{ id: "r", path: "/x", method: "POST", bodyIr: ir, responses: { 200: { ir } } }], policies: [] } as never;
    const oa = openapiFor(app) as { components: { schemas: Record<string, Record<string, unknown>> } };
    const body = oa.components.schemas["r.body"];
    expect(body.required).toEqual(["name", "bio", "profile"]);
    const props = body.properties as Record<string, Record<string, unknown>>;
    expect(props.bio.type).toEqual(["string", "null"]);
    expect(props.nickname.type).toBe("string");
  });
});
