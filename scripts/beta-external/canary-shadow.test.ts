/**
 * #1426 — canary-shadow mask scope. The harness used to mask every
 * `"instance"` member in every response body, so ordinary application
 * payloads differing in an application-level `instance` field compared
 * EQUAL (reproduced: baseline {"instance":"tenant-A"} vs candidate
 * {"instance":"tenant-B"} in application/json reported 0 divergences).
 * The mask must apply only to the top-level RFC 9457 `instance` member of
 * application/problem+json responses.
 */
import { describe, it, expect, afterEach } from "bun:test";
import { writeFileSync, unlinkSync } from "node:fs";
import { join } from "node:path";
import { tmpdir } from "node:os";
import { createServer } from "node:net";

const script = join(import.meta.dir, "canary-shadow.sh");

type Stub = ReturnType<typeof Bun.serve>;
const servers: Stub[] = [];
const manifests: string[] = [];

afterEach(() => {
  for (const s of servers.splice(0)) s.stop(true);
  for (const m of manifests.splice(0)) {
    try {
      unlinkSync(m);
    } catch {}
  }
});

function stub(handler: (req: Request) => Response): Stub {
  const s = Bun.serve({ hostname: "127.0.0.1", port: 0, fetch: handler });
  servers.push(s);
  return s;
}

async function run(base: Stub, cand: Stub, manifest: unknown) {
  const path = join(tmpdir(), `velqu-canary-mask-${Date.now()}-${Math.random().toString(36).slice(2)}.json`);
  writeFileSync(path, JSON.stringify(manifest));
  manifests.push(path);
  // async spawn (not spawnSync): the stub servers live in THIS process, so
  // the event loop must stay free to answer the child's fetches
  const proc = Bun.spawn(["bash", script, base.url.origin, cand.url.origin, path, "1"], {
    stdout: "pipe",
    stderr: "pipe",
  });
  const [out, err] = await Promise.all([
    new Response(proc.stdout).text(),
    new Response(proc.stderr).text(),
  ]);
  return { exit: await proc.exited, out, err };
}

const json = (status: number, ctype: string, body: unknown) =>
  new Response(JSON.stringify(body), { status, headers: { "content-type": ctype } });

// Raw body text: needed for values JSON.stringify cannot even represent
// (integers beyond 2^53, exponent overflow, duplicate members).
const raw = (status: number, ctype: string, body: string) =>
  new Response(body, { status, headers: { "content-type": ctype } });

describe("canary-shadow mask scope (#1426)", () => {
  it("masks the top-level instance member of problem responses (request-scoped)", async () => {
    const base = stub(() =>
      json(404, "application/problem+json", {
        type: "https://velqu.dev/problems/not-found",
        title: "Not Found",
        status: 404,
        instance: "/orders/abc/base-req-1",
      }),
    );
    const cand = stub(() =>
      json(404, "application/problem+json", {
        type: "https://velqu.dev/problems/not-found",
        title: "Not Found",
        status: 404,
        instance: "/orders/abc/cand-req-2",
      }),
    );
    const res = await run(base, cand, [{ method: "GET", path: "/orders/abc" }]);
    expect(res.exit).toBe(0);
    expect(res.out).toContain("0 divergences");
  });

  it("reports differing application-level instance values in ordinary JSON as divergence (was a false pass)", async () => {
    const base = stub(() => json(200, "application/json", { instance: "tenant-A", value: 1 }));
    const cand = stub(() => json(200, "application/json", { instance: "tenant-B", value: 1 }));
    const res = await run(base, cand, [{ method: "GET", path: "/data" }]);
    expect(res.exit).toBe(1);
    expect(res.err).toContain("DIVERGENCE");
    expect(res.out).toContain("1 divergences");
  });

  it("reports differing NESTED instance members in application JSON", async () => {
    const base = stub(() => json(200, "application/json", { payload: { instance: "a" } }));
    const cand = stub(() => json(200, "application/json", { payload: { instance: "b" } }));
    const res = await run(base, cand, [{ method: "GET", path: "/nested" }]);
    expect(res.exit).toBe(1);
    expect(res.err).toContain("DIVERGENCE");
  });

  it("identical application bodies with an instance field stay equivalent", async () => {
    const base = stub(() => json(200, "application/json", { instance: "tenant-A", value: 1 }));
    const cand = stub(() => json(200, "application/json", { instance: "tenant-A", value: 1 }));
    const res = await run(base, cand, [{ method: "GET", path: "/data" }]);
    expect(res.exit).toBe(0);
    expect(res.out).toContain("0 divergences");
  });

  it("still flags any other differing problem-body member", async () => {
    const base = stub(() =>
      json(422, "application/problem+json", {
        title: "Validation",
        status: 422,
        instance: "/x/base",
      }),
    );
    const cand = stub(() =>
      json(422, "application/problem+json", {
        title: "Validation (changed)",
        status: 422,
        instance: "/x/cand",
      }),
    );
    const res = await run(base, cand, [{ method: "GET", path: "/x" }]);
    expect(res.exit).toBe(1);
    expect(res.err).toContain("DIVERGENCE");
  });
});

describe("canary-shadow mask is lossless (Dot #1431)", () => {
  // The mask must preserve every other member byte-for-byte. Parsing and
  // re-serializing the problem body collapses values JS numbers cannot
  // represent, so genuinely different bodies compared equal (false PASS).
  it("reports differing integers beyond 2^53 in a problem body as divergence", async () => {
    const base = stub(() =>
      raw(422, "application/problem+json",
        '{"title":"Validation","status":422,"instance":"/x/base","code":9007199254740993}'),
    );
    const cand = stub(() =>
      raw(422, "application/problem+json",
        '{"title":"Validation","status":422,"instance":"/x/cand","code":9007199254740992}'),
    );
    const res = await run(base, cand, [{ method: "GET", path: "/x" }]);
    expect(res.exit).toBe(1);
    expect(res.out).toContain("verdict=FAIL");
    expect(res.err).toContain("DIVERGENCE");
  });

  it("reports differing exponent-overflow numbers in a problem body as divergence", async () => {
    const base = stub(() =>
      raw(422, "application/problem+json",
        '{"title":"Validation","status":422,"instance":"/x/base","limit":1e999}'),
    );
    const cand = stub(() =>
      raw(422, "application/problem+json",
        '{"title":"Validation","status":422,"instance":"/x/cand","limit":2e999}'),
    );
    const res = await run(base, cand, [{ method: "GET", path: "/x" }]);
    expect(res.exit).toBe(1);
    expect(res.out).toContain("verdict=FAIL");
  });

  it("identical unrepresentable numbers still pass with only instance masked (incl. escaped key)", async () => {
    const base = stub(() =>
      raw(422, "application/problem+json",
        '{"title":"Validation","status":422,"instance":"/x/base","code":9007199254740993,"limit":1e999}'),
    );
    const cand = stub(() =>
      raw(422, "application/problem+json",
        '{"title":"Validation","status":422,"inst\\u0061nce":"/x/cand","code":9007199254740993,"limit":1e999}'),
    );
    // Escaped key decodes to the same member name; masking is textual, so
    // the key bytes themselves still differ and must be reported, not
    // silently normalized away. Use identical key bytes for the PASS leg:
    const candSameKey = stub(() =>
      raw(422, "application/problem+json",
        '{"title":"Validation","status":422,"instance":"/x/cand","code":9007199254740993,"limit":1e999}'),
    );
    const pass = await run(base, candSameKey, [{ method: "GET", path: "/x" }]);
    expect(pass.exit).toBe(0);
    expect(pass.out).toContain("verdict=PASS");
    const escaped = await run(base, cand, [{ method: "GET", path: "/x" }]);
    expect(escaped.exit).toBe(1);
    expect(escaped.out).toContain("verdict=FAIL");
  });

  it("preserves duplicate members instead of collapsing them", async () => {
    const base = stub(() =>
      raw(422, "application/problem+json",
        '{"title":"Validation","status":422,"instance":"/x/base","tag":"a","tag":"b"}'),
    );
    const cand = stub(() =>
      raw(422, "application/problem+json",
        '{"title":"Validation","status":422,"instance":"/x/cand","tag":"b"}'),
    );
    const res = await run(base, cand, [{ method: "GET", path: "/x" }]);
    expect(res.exit).toBe(1);
    expect(res.out).toContain("verdict=FAIL");
  });
});

describe("canary-shadow byte-level comparison (Dot #1431 89)", () => {
  // res.text() lossy-decodes: distinct invalid UTF-8 sequences both become
  // U+FFFD, so different raw bodies compared equal (false PASS). Comparison
  // must be on raw bytes; the textual instance mask may only run on a
  // strictly decoded UTF-8 problem body, anything else is INCONCLUSIVE.
  const bytes = (status: number, ctype: string, body: Uint8Array) =>
    new Response(body, { status, headers: { "content-type": ctype } });
  const enc = (s: string) => new TextEncoder().encode(s);
  const cat = (...parts: Uint8Array[]) => {
    const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
    let off = 0;
    for (const p of parts) { out.set(p, off); off += p.length; }
    return out;
  };

  it("reports differing invalid UTF-8 bytes in a non-problem body as divergence", async () => {
    const base = stub(() => bytes(200, "application/octet-stream", cat(enc("v"), new Uint8Array([0xff]))));
    const cand = stub(() => bytes(200, "application/octet-stream", cat(enc("v"), new Uint8Array([0xfe]))));
    const res = await run(base, cand, [{ method: "GET", path: "/bin" }]);
    expect(res.exit).toBe(1);
    expect(res.out).toContain("verdict=FAIL");
    expect(res.err).toContain("DIVERGENCE");
  });

  it("identical invalid UTF-8 bytes in a non-problem body stay equivalent", async () => {
    const body = cat(enc("v"), new Uint8Array([0xff, 0xfe, 0x80]));
    const base = stub(() => bytes(200, "application/octet-stream", body));
    const cand = stub(() => bytes(200, "application/octet-stream", body));
    const res = await run(base, cand, [{ method: "GET", path: "/bin" }]);
    expect(res.exit).toBe(0);
    expect(res.out).toContain("verdict=PASS");
  });

  it("invalid UTF-8 in a problem body is INCONCLUSIVE, never masked or lossy-compared", async () => {
    const mk = (inst: string, tail: number) =>
      cat(enc(`{"title":"Validation","status":422,"instance":"${inst}","note":"`),
        new Uint8Array([tail]), enc('"}'));
    const base = stub(() => bytes(422, "application/problem+json", mk("/x/base", 0xff)));
    const cand = stub(() => bytes(422, "application/problem+json", mk("/x/cand", 0xfe)));
    const res = await run(base, cand, [{ method: "GET", path: "/x" }]);
    expect(res.exit).toBe(3);
    expect(res.out).toContain("verdict=INCONCLUSIVE");
  });

  it("unsupported charset on a problem body is INCONCLUSIVE", async () => {
    const body = '{"title":"Validation","status":422,"instance":"/x/base"}';
    const base = stub(() => raw(422, "application/problem+json; charset=utf-16", body));
    const cand = stub(() => raw(422, "application/problem+json; charset=utf-16",
      body.replace("base", "cand")));
    const res = await run(base, cand, [{ method: "GET", path: "/x" }]);
    expect(res.exit).toBe(3);
    expect(res.out).toContain("verdict=INCONCLUSIVE");
  });

  it("explicit charset=utf-8 problem body still masks instance and passes", async () => {
    const base = stub(() => raw(422, "application/problem+json; charset=utf-8",
      '{"title":"Validation","status":422,"instance":"/x/base"}'));
    const cand = stub(() => raw(422, "application/problem+json; charset=UTF-8",
      '{"title":"Validation","status":422,"instance":"/x/cand"}'));
    const res = await run(base, cand, [{ method: "GET", path: "/x" }]);
    expect(res.exit).toBe(0);
    expect(res.out).toContain("verdict=PASS");
  });
});

describe("canary-shadow verdict fail-closed (Packet 3C)", () => {
  it("empty manifest is INCONCLUSIVE, never PASS", async () => {
    const base = stub(() => json(200, "application/json", { ok: true }));
    const cand = stub(() => json(200, "application/json", { ok: true }));
    const res = await run(base, cand, []);
    expect(res.exit).toBe(3);
    expect(res.out).toContain("verdict=INCONCLUSIVE");
  });
  it("transport error (missing data) is INCONCLUSIVE exit 3", async () => {
    const base = stub(() => json(200, "application/json", { ok: true }));
    const cand = stub(() => json(200, "application/json", { ok: true }));
    cand.stop(true);
    const res = await run(base, cand, [{ method: "GET", path: "/x" }]);
    expect(res.exit).toBe(3);
    expect(res.out).toContain("verdict=INCONCLUSIVE");
  });
  it("explicit PASS only on complete equivalent sample; FAIL on divergence", async () => {
    const base = stub(() => json(200, "application/json", { ok: true }));
    const same = stub(() => json(200, "application/json", { ok: true }));
    const pass = await run(base, same, [{ method: "GET", path: "/x" }]);
    expect(pass.exit).toBe(0); expect(pass.out).toContain("verdict=PASS");
    const diff = stub(() => json(200, "application/json", { ok: false }));
    const fail = await run(base, diff, [{ method: "GET", path: "/x" }]);
    expect(fail.exit).toBe(1); expect(fail.out).toContain("verdict=FAIL");
  });
  it("FAIL takes precedence over INCONCLUSIVE in the same run", async () => {
    const base = stub(() => json(200, "application/json", { ok: true }));
    // Raw TCP candidate: /diff answers a diverging body, /boom drops the
    // connection (transport error = inconclusive). Both in one manifest:
    // precedence FAIL > INCONCLUSIVE, so exit must be 1, never 3.
    const net = createServer((socket) => {
      socket.once("data", (chunk) => {
        const path = chunk.toString().split(" ")[1];
        if (path === "/boom") { socket.destroy(); return; }
        const body = JSON.stringify({ ok: false });
        socket.end(
          `HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: ${body.length}\r\nconnection: close\r\n\r\n${body}`,
        );
      });
    });
    await new Promise<void>((resolve) => net.listen(0, "127.0.0.1", resolve));
    const addr = net.address() as { port: number };
    const cand = {
      url: new URL(`http://127.0.0.1:${addr.port}`),
      stop: () => net.close(),
    } as unknown as Stub;
    servers.push(cand);
    const res = await run(base, cand, [
      { method: "GET", path: "/diff" },
      { method: "GET", path: "/boom" },
    ]);
    expect(res.exit).toBe(1);
    expect(res.out).toContain("verdict=FAIL");
    expect(res.out).toContain("1 divergences");
    expect(res.out).toContain("1 inconclusive");
  });
});

describe("canary-shadow redirect + metadata precedence (Astra #1431 89)", () => {
  // fetch must not follow redirects: following compares landing pages and
  // PASSes services whose redirect status/target diverge.
  const redirector = (target: string) =>
    stub((req) => {
      const path = new URL(req.url).pathname;
      if (path === "/old")
        return new Response(null, { status: 302, headers: { location: target } });
      return json(200, "application/json", { ok: true }); // identical landing page
    });

  it("differing redirect targets are divergence even with identical landing pages", async () => {
    const res = await run(redirector("/a"), redirector("/b"), [{ method: "GET", path: "/old" }]);
    expect(res.exit).toBe(1);
    expect(res.out).toContain("verdict=FAIL");
    expect(res.err).toContain("location /a vs /b");
  });

  it("identical redirects stay equivalent (not followed)", async () => {
    const res = await run(redirector("/a"), redirector("/a"), [{ method: "GET", path: "/old" }]);
    expect(res.exit).toBe(0);
    expect(res.out).toContain("verdict=PASS");
  });

  it("status mismatch is FAIL even when body encoding is unsupported", async () => {
    const body = '{"title":"Validation","status":422,"instance":"/x/base"}';
    const base = stub(() => raw(422, "application/problem+json; charset=utf-16", body));
    const cand = stub(() => raw(404, "application/problem+json; charset=utf-16", body));
    const res = await run(base, cand, [{ method: "GET", path: "/x" }]);
    expect(res.exit).toBe(1);
    expect(res.out).toContain("verdict=FAIL");
    expect(res.out).toContain("1 divergences");
    expect(res.out).toContain("0 inconclusive");
    expect(res.err).toContain("status 422 vs 404");
  });

  it("content-type mismatch is FAIL even when body encoding is unsupported", async () => {
    const body = '{"title":"Validation","status":422,"instance":"/x/base"}';
    const base = stub(() => raw(422, "application/problem+json; charset=utf-16", body));
    const cand = stub(() => raw(422, "application/json; charset=utf-16", body));
    const res = await run(base, cand, [{ method: "GET", path: "/x" }]);
    expect(res.exit).toBe(1);
    expect(res.out).toContain("verdict=FAIL");
    expect(res.out).toContain("0 inconclusive");
    expect(res.err).toContain("ctype application/problem+json vs application/json");
  });
});

describe("canary-shadow Content-Type quoted-string + charset ambiguity (Astra #1431 89)", () => {
  // Naive split(";") + last-charset-wins false-PASSed ambiguous charsets:
  // charset="utf-8;foo" truncated to utf-8, and a conflicting first
  // charset was overwritten by a later utf-8. Quoted ";" / fake charset=
  // inside quotes is data; duplicate/malformed charset is INCONCLUSIVE.
  const problem = (inst: string) =>
    `{"title":"Validation","status":422,"instance":"${inst}"}`;
  const pair = (ctype: string) => [
    stub(() => raw(422, ctype, problem("/x/base"))),
    stub(() => raw(422, ctype, problem("/x/cand"))),
  ] as const;

  it("quoted fake charset + semicolon in another parameter is data, real charset=utf-8 passes", async () => {
    const [base, cand] = pair(
      'application/problem+json; note="a;charset=utf-16;b"; charset="utf-8"',
    );
    const res = await run(base, cand, [{ method: "GET", path: "/x" }]);
    expect(res.exit).toBe(0);
    expect(res.out).toContain("verdict=PASS");
  });

  it("escaped quote inside a quoted parameter does not end it early", async () => {
    const [base, cand] = pair(
      'application/problem+json; note="a\\";charset=utf-16"; charset=utf-8',
    );
    const res = await run(base, cand, [{ method: "GET", path: "/x" }]);
    expect(res.exit).toBe(0);
    expect(res.out).toContain("verdict=PASS");
  });

  it('charset="utf-8;foo" is INCONCLUSIVE exit 3, not truncated to utf-8', async () => {
    const [base, cand] = pair('application/problem+json; charset="utf-8;foo"');
    const res = await run(base, cand, [{ method: "GET", path: "/x" }]);
    expect(res.exit).toBe(3);
    expect(res.out).toContain("verdict=INCONCLUSIVE");
    expect(res.err).toContain("ambiguous=true");
  });

  it("conflicting duplicate charset is INCONCLUSIVE exit 3 in either order", async () => {
    for (const ctype of [
      "application/problem+json; charset=utf-16; charset=utf-8",
      "application/problem+json; charset=utf-8; charset=utf-16",
      'application/problem+json; charset="utf-8"; charset=utf-16',
    ]) {
      const [base, cand] = pair(ctype);
      const res = await run(base, cand, [{ method: "GET", path: "/x" }]);
      expect(res.exit).toBe(3);
      expect(res.out).toContain("verdict=INCONCLUSIVE");
    }
  });

  it("duplicate identical charset is ambiguous INCONCLUSIVE exit 3", async () => {
    const [base, cand] = pair("application/problem+json; charset=utf-8; charset=UTF-8");
    const res = await run(base, cand, [{ method: "GET", path: "/x" }]);
    expect(res.exit).toBe(3);
    expect(res.out).toContain("verdict=INCONCLUSIVE");
  });

  it("unterminated quoted-string is INCONCLUSIVE exit 3", async () => {
    for (const ctype of [
      'application/problem+json; charset="utf-8',
      'application/problem+json; note="open; charset=utf-8',
    ]) {
      const [base, cand] = pair(ctype);
      const res = await run(base, cand, [{ method: "GET", path: "/x" }]);
      expect(res.exit).toBe(3);
      expect(res.out).toContain("verdict=INCONCLUSIVE");
    }
  });

  it("valueless or empty charset is INCONCLUSIVE exit 3, never defaulted", async () => {
    for (const ctype of [
      "application/problem+json; charset",
      "application/problem+json; charset=",
      'application/problem+json; charset=""',
      'application/problem+json; charset=" utf-8 "',
    ]) {
      const [base, cand] = pair(ctype);
      const res = await run(base, cand, [{ method: "GET", path: "/x" }]);
      expect(res.exit).toBe(3);
      expect(res.out).toContain("verdict=INCONCLUSIVE");
    }
  });

  it("status mismatch still FAILs over ambiguous charset (metadata precedence)", async () => {
    const ctype = "application/problem+json; charset=utf-16; charset=utf-8";
    const base = stub(() => raw(422, ctype, problem("/x/base")));
    const cand = stub(() => raw(404, ctype, problem("/x/base")));
    const res = await run(base, cand, [{ method: "GET", path: "/x" }]);
    expect(res.exit).toBe(1);
    expect(res.out).toContain("verdict=FAIL");
    expect(res.out).toContain("0 inconclusive");
  });

  // Dot #1431 89: token grammar must cover every bare parameter value,
  // not just charset; separators are only legal inside quoted-string.
  it("invalid bare parameter values are INCONCLUSIVE exit 3", async () => {
    for (const ctype of [
      "application/problem+json; note=a/b; charset=utf-8",
      "application/problem+json; note=a,b; charset=utf-8",
      "application/problem+json; note=a=b; charset=utf-8",
      "application/problem+json; note=(x); charset=utf-8",
      "application/problem+json; note=a[b]; charset=utf-8",
      "application/problem+json; charset=utf-8/x",
      // RFC 9110 5.6.6: no whitespace around "=" in parameters.
      "application/problem+json; charset = utf-8",
      "application/problem+json; charset= utf-8",
      "application/problem+json; charset =utf-8",
    ]) {
      const [base, cand] = pair(ctype);
      const res = await run(base, cand, [{ method: "GET", path: "/x" }]);
      expect(res.exit).toBe(3);
      expect(res.out).toContain("verdict=INCONCLUSIVE");
      expect(res.err).toContain("ambiguous=true");
    }
  });

  it("same separators inside a valid quoted-string are data and pass", async () => {
    const [base, cand] = pair(
      'application/problem+json; note="a/b, c=d (x) [y]"; charset=utf-8',
    );
    const res = await run(base, cand, [{ method: "GET", path: "/x" }]);
    expect(res.exit).toBe(0);
    expect(res.out).toContain("verdict=PASS");
  });

  it("valid bare token values on non-charset parameters pass", async () => {
    const [base, cand] = pair(
      "application/problem+json; note=abc-1.2_x; charset=utf-8",
    );
    const res = await run(base, cand, [{ method: "GET", path: "/x" }]);
    expect(res.exit).toBe(0);
    expect(res.out).toContain("verdict=PASS");
  });

  it("status mismatch FAILs over invalid bare value (metadata precedence)", async () => {
    const ctype = "application/problem+json; note=a/b; charset=utf-8";
    const base = stub(() => raw(422, ctype, problem("/x/base")));
    const cand = stub(() => raw(404, ctype, problem("/x/base")));
    const res = await run(base, cand, [{ method: "GET", path: "/x" }]);
    expect(res.exit).toBe(1);
    expect(res.out).toContain("verdict=FAIL");
    expect(res.out).toContain("0 inconclusive");
  });
});

describe("canary-shadow empty vs missing Content-Type (Dot #1431 89)", () => {
  // Raw TCP: fetch/Response normalization may drop an empty header, so
  // empty-vs-missing must be exercised on the wire.
  const wire = (ctypeLine: string | null, body = '{"ok":true}', status = 200) => {
    const net = createServer((socket) => {
      socket.once("data", () => {
        socket.end(
          `HTTP/1.1 ${status} X\r\n${ctypeLine === null ? "" : `content-type:${ctypeLine}\r\n`}content-length: ${body.length}\r\nconnection: close\r\n\r\n${body}`,
        );
      });
    });
    return new Promise<Stub>((resolve) => {
      net.listen(0, "127.0.0.1", () => {
        const addr = net.address() as { port: number };
        const s = {
          url: new URL(`http://127.0.0.1:${addr.port}`),
          stop: () => net.close(),
        } as unknown as Stub;
        servers.push(s);
        resolve(s);
      });
    });
  };

  it("both missing Content-Type: byte comparison is exact, PASS", async () => {
    const res = await run(await wire(null), await wire(null), [{ method: "GET", path: "/x" }]);
    expect(res.exit).toBe(0);
    expect(res.out).toContain("verdict=PASS");
  });

  it("both empty Content-Type: present-but-empty is ambiguous INCONCLUSIVE exit 3", async () => {
    const res = await run(await wire(""), await wire(""), [{ method: "GET", path: "/x" }]);
    expect(res.exit).toBe(3);
    expect(res.out).toContain("verdict=INCONCLUSIVE");
    expect(res.err).toContain("ambiguous=true");
  });

  it("whitespace-only Content-Type is empty, INCONCLUSIVE exit 3", async () => {
    const res = await run(await wire("   "), await wire("   "), [{ method: "GET", path: "/x" }]);
    expect(res.exit).toBe(3);
    expect(res.out).toContain("verdict=INCONCLUSIVE");
  });

  it("empty vs missing is metadata divergence FAIL, not inconclusive (precedence)", async () => {
    for (const [b, c] of [["", null], [null, ""]] as const) {
      const res = await run(await wire(b), await wire(c), [{ method: "GET", path: "/x" }]);
      expect(res.exit).toBe(1);
      expect(res.out).toContain("verdict=FAIL");
      expect(res.out).toContain("0 inconclusive");
      expect(res.err).toContain("ctype");
    }
  });

  it("missing vs typed Content-Type is FAIL", async () => {
    const res = await run(
      await wire(null),
      await wire(" application/json"),
      [{ method: "GET", path: "/x" }],
    );
    expect(res.exit).toBe(1);
    expect(res.out).toContain("verdict=FAIL");
  });
});
