#!/usr/bin/env bash
# #1419 — Canary Phase-0 synthetic-shadow driver (M7-006 machinery).
#
# Mirrors a request manifest to a BASELINE and a CANDIDATE service and
# validates response equivalence per CANARY_PROGRAM.md Phase 0: HTTP
# compliance, response equivalence, zero unhandled panics (any 5xx is a
# divergence unless the manifest declares it expected).
#
# Assignment-agnostic by design: which services it points at is the
# owner's canary-assignment decision (#1321 item 2); this harness only
# needs two base URLs and a manifest. Running it proves NOTHING about a
# canary by itself — Phase 0 evidence requires the owner-named
# baseline/candidate pair and its recorded transcript.
#
# Usage:
#   scripts/beta-external/canary-shadow.sh BASE_URL CAND_URL MANIFEST.json [passes]
#
# Manifest: [{"method":"GET","path":"/health/live","body":null,"headers":{}}, ...]
# Comparison: status (exact), content-type (normalized, exact), Location
# header (exact; redirects are NOT followed — a 3xx is itself the response
# under comparison, so differing redirect status/target can never be
# masked by both sides landing on an equivalent final page), body
# (RAW BYTES exact, after masking the top-level RFC 9457 `instance`
# member of application/problem+json responses ONLY — it is
# request-scoped by definition and can never match across two services.
# Application payload members named "instance" are DATA and are compared
# exactly, #1426. The mask is lossless/textual and runs only on a
# strictly decoded UTF-8 problem body: every other member is preserved
# byte-for-byte, including numbers JS cannot represent. A problem body
# that is not valid UTF-8, any body declaring a non-UTF-8 charset, or a
# Content-Type whose charset is ambiguous/conflicting/malformed
# (duplicate charset, unterminated quoted-string, valueless parameter;
# quoted-string parameters are parsed as quoted-strings, so ";" or a
# fake charset= inside quotes is data, not syntax) is INCONCLUSIVE
# (unsupported/ambiguous encoding, fail-closed) — bodies are never
# lossy-decoded for comparison, so distinct invalid byte sequences can
# never collapse into equality.)
# Manifests must otherwise avoid per-instance volatile fields (ids,
# timestamps); extend the mask if a workload needs more.
set -uo pipefail

BASE="${1:?usage: canary-shadow.sh BASE_URL CAND_URL MANIFEST.json [passes]}"
CAND="${2:?usage: canary-shadow.sh BASE_URL CAND_URL MANIFEST.json [passes]}"
MANIFEST="${3:?usage: canary-shadow.sh BASE_URL CAND_URL MANIFEST.json [passes]}"
PASSES="${4:-1}"

BUN="${BUN:-bun}"
command -v "$BUN" >/dev/null 2>&1 || { echo "canary-shadow: bun not found (set BUN=...)" >&2; exit 2; }
[ -f "$MANIFEST" ] || { echo "canary-shadow: manifest not found: $MANIFEST" >&2; exit 2; }

echo "canary-shadow: baseline=$BASE candidate=$CAND manifest=$MANIFEST passes=$PASSES"

"$BUN" -e '
const [base, cand, manifestPath, passesArg] = process.argv.slice(1);
const passes = Number(passesArg ?? "1");
let manifest;
try { manifest = JSON.parse(await Bun.file(manifestPath).text()); } catch(e) {
  console.log(`canary-shadow: verdict=INCONCLUSIVE reason=manifest-unparseable ${e}`); process.exit(3);
}
// Verdict precedence FAIL > INCONCLUSIVE > PASS. Only explicit PASS may
// promote/deploy; INCONCLUSIVE (missing/incomparable data, incomplete
// sample) is fail-closed. Masking risk: only problem+json instance masked.
if (!Array.isArray(manifest) || manifest.length===0 || !Number.isInteger(passes) || passes<1 ||
    manifest.some(r=>!r || typeof r.path!=="string" || !r.path.startsWith("/"))) {
  console.log("canary-shadow: verdict=INCONCLUSIVE reason=incomplete-manifest-or-passes"); process.exit(3);
}

// #1426: only the request-scoped RFC 9457 `instance` member of a PROBLEM
// response is masked — never application payload members of the same
// name. The old body-wide regex masked every "instance" member in every
// body, so a candidate returning {"instance":"tenant-B",...} in ordinary
// application/json compared equal to a baseline returning tenant-A.
//
// The mask is LOSSLESS and textual: JSON.parse only validates that the
// body is a JSON object; the compared output is the original bytes with
// just the top-level `instance` string value span(s) replaced by "*".
// Re-serializing the parsed value (the previous implementation) silently
// collapsed values JS cannot represent — integers beyond 2^53
// (9007199254740993 vs ...992), exponent overflow (1e999 vs 2e999, both
// Infinity then null), duplicate members — so different problem bodies
// compared equal and the run could false-PASS. Every other member, its
// formatting and its exact number text are preserved byte-for-byte; any
// scan anomaly falls back to the unmasked bytes (divergence, never a
// false pass).
const mask = (ctype, body) => {
  if (ctype !== "application/problem+json") return body;
  let v;
  try { v = JSON.parse(body); } catch {
    return body; // non-JSON problem body: compare bytes as-is
  }
  if (!v || typeof v !== "object" || Array.isArray(v)) return body;
  const spans = [];
  let i = 0;
  const ws = () => { while (i < body.length && " \t\n\r".includes(body[i])) i++; };
  const scanString = () => { // body[i] is the opening quote
    const start = i; i++;
    while (i < body.length) {
      const ch = body[i];
      if (ch === "\\") { i += 2; continue; }
      i++;
      if (ch === "\"") return [start, i];
    }
    return null;
  };
  const scanValue = () => {
    ws();
    const start = i, ch = body[i];
    if (ch === "\"") { const s = scanString(); return s && [start, s[1]]; }
    if (ch === "{" || ch === "[") {
      let depth = 0;
      while (i < body.length) {
        const c = body[i];
        if (c === "\"") { if (!scanString()) return null; continue; }
        if (c === "{" || c === "[") depth++;
        else if (c === "}" || c === "]") {
          depth--; i++;
          if (depth === 0) return [start, i];
          continue;
        }
        i++;
      }
      return null;
    }
    while (i < body.length && !" \t\n\r,}]".includes(body[i])) i++;
    return i > start ? [start, i] : null;
  };
  ws();
  if (body[i] !== "{") return body;
  i++; ws();
  if (body[i] === "}") {
    i++;
  } else {
    for (;;) {
      ws();
      if (body[i] !== "\"") return body;
      const keySpan = scanString();
      if (!keySpan) return body;
      let key;
      try { key = JSON.parse(body.slice(keySpan[0], keySpan[1])); } catch { return body; }
      ws();
      if (body[i] !== ":") return body;
      i++;
      const valSpan = scanValue();
      if (!valSpan) return body;
      if (key === "instance" && body[valSpan[0]] === "\"") spans.push(valSpan);
      ws();
      if (body[i] === ",") { i++; continue; }
      if (body[i] === "}") { i++; break; }
      return body;
    }
  }
  ws();
  if (i !== body.length || spans.length === 0) return body;
  let out = body;
  for (const [s, e] of spans.reverse()) out = out.slice(0, s) + "\"*\"" + out.slice(e);
  return out;
};

// Byte-level comparison (Dot #1431 89): res.text() lossy-decodes, so
// distinct invalid UTF-8 sequences both became U+FFFD and different raw
// bodies compared equal (false PASS). Bodies are read as raw bytes and
// compared as bytes. The textual instance mask runs ONLY on a problem
// body that strictly decodes as UTF-8 (fatal decoder, BOM preserved so
// re-encoding round-trips); a declared non-UTF-8 charset or invalid
// UTF-8 in a problem body is unsupported encoding => INCONCLUSIVE,
// never a lossy comparison. Non-problem bodies need no decoding at all:
// byte equality is exact for any encoding.
// Content-Type parsing (Astra #1431 89): parameters are split on ";"
// OUTSIDE quoted-strings only, quoted values are unescaped as
// quoted-pairs, and anything ambiguous is fail-closed INCONCLUSIVE —
// never a guessed charset. The old naive split(";") + last-charset-wins
// false-PASSed e.g. charset="utf-8;foo" (split truncated it to utf-8)
// and charset=utf-16; charset=utf-8 (the conflicting first charset was
// silently overwritten). Duplicate charset (even identical), a charset
// with no/empty/invalid value, an unterminated or malformed
// quoted-string, a valueless parameter, or a malformed media type all
// mark the header ambiguous; comparableBytes then refuses the body.
// Metadata (status/ctype/Location) divergence still FAILs first.
// Token grammar applies to EVERY bare parameter value, not just charset
// (Dot #1431 89): note=a/b, note=a,b, note=a=b are not RFC 9110 tokens
// and must be ambiguous, while the same bytes inside a valid
// quoted-string (note="a/b, c=d") are data and pass. Empty vs missing
// Content-Type are distinct: missing => ctype null (byte comparison
// still exact), present-but-empty/whitespace => ctype "" + ambiguous
// (INCONCLUSIVE when both sides empty; metadata FAIL when only one
// side is empty, since null !== "" — precedence preserved).
const parseCtype = (header) => {
  if (header === null || header === undefined)
    return { ctype: null, charset: null, ambiguous: false };
  let ambiguous = false;
  const parts = [];
  let cur = "", inQuote = false;
  for (let i = 0; i < header.length; i++) {
    const ch = header[i];
    if (inQuote && ch === "\\" && i + 1 < header.length) {
      cur += ch + header[++i]; // quoted-pair: next char is data, not syntax
      continue;
    }
    if (ch === "\"") inQuote = !inQuote;
    if (ch === ";" && !inQuote) { parts.push(cur); cur = ""; continue; }
    cur += ch;
  }
  parts.push(cur);
  if (inQuote) ambiguous = true; // unterminated quoted-string
  const token = /^[!#$%&\x27*+\-.^_`|~0-9A-Za-z]+$/; // \x27 = apostrophe (bash quoting)
  const ctype = parts[0].trim().toLowerCase();
  const slash = ctype.indexOf("/");
  if (ctype !== "" &&
      (slash <= 0 || !token.test(ctype.slice(0, slash)) || !token.test(ctype.slice(slash + 1))))
    ambiguous = true;
  if (ctype === "") ambiguous = true; // present but no media type (incl. empty)
  // Whole-value quoted-string -> unescaped value, or null if malformed.
  const unquote = (raw) => {
    let out = "";
    for (let i = 1; i < raw.length; i++) {
      const ch = raw[i];
      if (ch === "\\") {
        if (i + 1 >= raw.length) return null;
        out += raw[++i];
      } else if (ch === "\"") {
        return i === raw.length - 1 ? out : null; // trailing junk after close
      } else if (ch < " " || ch === "\x7f") return null;
      else out += ch;
    }
    return null; // never closed
  };
  let charset = null, charsetSeen = false;
  for (const p of parts.slice(1)) {
    const seg = p.trim();
    const eq = seg.indexOf("=");
    if (seg === "" || eq <= 0) { ambiguous = true; continue; }
    // RFC 9110 5.6.6: parameters allow no whitespace around "="
    // (unlike auth-param BWS); "charset = utf-8" is malformed.
    if (/\s/.test(seg[eq - 1]) || /\s/.test(seg[eq + 1] || "")) {
      ambiguous = true; continue;
    }
    const name = seg.slice(0, eq).toLowerCase();
    const rawVal = seg.slice(eq + 1);
    if (!token.test(name) || rawVal === "") { ambiguous = true; continue; }
    let value;
    if (rawVal.startsWith("\"")) {
      value = unquote(rawVal);
      if (value === null) { ambiguous = true; continue; }
    } else if (!token.test(rawVal)) {
      ambiguous = true; continue; // bare value must be a full RFC 9110 token
    } else value = rawVal;
    if (name === "charset") {
      if (charsetSeen) ambiguous = true; // duplicate: conflicting or not, ambiguous
      charsetSeen = true;
      if (!token.test(value)) ambiguous = true; // empty/spaces/";" inside quotes
      charset = value.toLowerCase();
    }
  }
  return { ctype, charset, ambiguous };
};
const utf8Strict = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });
const utf8Encode = new TextEncoder();
// Returns comparable bytes, or null for unsupported encoding.
const comparableBytes = ({ ctype, charset, ambiguous, bytes }) => {
  if (ambiguous) return null;
  if (charset !== null && charset !== "utf-8" && charset !== "utf8") return null;
  if (ctype !== "application/problem+json") return bytes;
  let text;
  try { text = utf8Strict.decode(bytes); } catch { return null; }
  return utf8Encode.encode(mask(ctype, text));
};
const bytesEqual = (a, b) => a.length === b.length && a.every((v, idx) => v === b[idx]);
const hexPreview = (bytes) =>
  `${bytes.length}B:${[...bytes.slice(0, 24)].map((v) => v.toString(16).padStart(2, "0")).join("")}`;

const one = async (root, req) => {
  const res = await fetch(root + req.path, {
    method: req.method ?? "GET",
    // Manual: never follow. Following would compare the final landing
    // responses and could PASS two services whose redirect status/target
    // diverge (Astra #1431 89).
    redirect: "manual",
    headers: { ...(req.body ? { "content-type": "application/json" } : {}), ...(req.headers ?? {}) },
    body: req.body ? JSON.stringify(req.body) : undefined,
  });
  const { ctype, charset, ambiguous } = parseCtype(res.headers.get("content-type"));
  return {
    status: res.status, ctype, charset, ambiguous,
    location: res.headers.get("location"),
    bytes: new Uint8Array(await res.arrayBuffer()),
  };
};

let divergences = 0, unhandled5xx = 0, compared = 0, inconclusive = 0;
for (let p = 1; p <= passes; p++) {
  for (const req of manifest) {
    const label = `${req.method ?? "GET"} ${req.path}`;
    let b, c;
    try {
      [b, c] = await Promise.all([one(base, req), one(cand, req)]);
    } catch (e) {
      console.error(`INCONCLUSIVE ${label}: transport error, data missing/not comparable — ${e}`);
      inconclusive++; continue;
    }
    if (b.status >= 500 || c.status >= 500) {
      compared++;
      console.error(`DIVERGENCE ${label}: unhandled 5xx (baseline ${b.status}, candidate ${c.status})`);
      unhandled5xx++; divergences++; continue;
    }
    // Metadata divergence is a confirmed FAIL and takes precedence over
    // body-encoding INCONCLUSIVE (Astra #1431 89): status/content-type/
    // Location are comparable regardless of body encoding, so an
    // unsupported-encoding body must never downgrade a proven mismatch
    // to inconclusive. Encoding only decides when metadata matches.
    const fields = [];
    if (b.status !== c.status) fields.push(`status ${b.status} vs ${c.status}`);
    if (b.ctype !== c.ctype) fields.push(`ctype ${b.ctype} vs ${c.ctype}`);
    if (b.location !== c.location) fields.push(`location ${b.location} vs ${c.location}`);
    const bBytes = comparableBytes(b), cBytes = comparableBytes(c);
    if (bBytes === null || cBytes === null) {
      if (fields.length) {
        compared++;
        console.error(`DIVERGENCE ${label}: ${fields.join("; ")} (body encoding unsupported, not compared)`);
        divergences++;
      } else {
        console.error(`INCONCLUSIVE ${label}: unsupported/ambiguous encoding (baseline charset=${b.charset} ambiguous=${b.ambiguous}, candidate charset=${c.charset} ambiguous=${c.ambiguous}), body not strictly decodable UTF-8 problem JSON`);
        inconclusive++;
      }
      continue;
    }
    compared++;
    if (!bytesEqual(bBytes, cBytes)) fields.push(`body ${hexPreview(bBytes)} vs ${hexPreview(cBytes)}`);
    if (fields.length) {
      console.error(`DIVERGENCE ${label}: ${fields.join("; ")}`);
      divergences++;
    }
  }
}
const expected = manifest.length * passes;
if (compared + inconclusive !== expected || compared === 0) inconclusive++;
const verdict = divergences > 0 ? "FAIL" : inconclusive > 0 ? "INCONCLUSIVE" : "PASS";
console.log(`canary-shadow: verdict=${verdict} ${compared}/${expected} comparisons, ${divergences} divergences (${unhandled5xx} unhandled-5xx), ${inconclusive} inconclusive over ${passes} pass(es)`);
process.exit(verdict === "PASS" ? 0 : verdict === "FAIL" ? 1 : 3);
' "$BASE" "$CAND" "$MANIFEST" "$PASSES"
exit $?
