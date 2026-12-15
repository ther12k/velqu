#!/usr/bin/env python3
"""Offline metadata consistency guard (Packet 6, D4 fail-closed default).

Asserts, without any network/registry access:
- root LICENSE is MIT and workspace.package carries license=MIT,
  the canonical repository, and publish=false;
- every crate named in workspace.members inherits license/repository/publish,
  and no crate manifest exists outside that member list;
- npm packages match the explicit owner-approved inventory below exactly:
  publishable ones are non-private with license=MIT, internal ones stay
  `private: true`; any status change or unknown package fails closed;
- KNOWN-LIMITATIONS carries no stale pre-decision wording;
- the narrowed startup claim (#1428) stays honest in AGENTS.md,
  docs/beta/ARCHITECTURE.md, and docs/beta/KNOWN-LIMITATIONS.md: each
  doc carries the canonical scoped disclosure verbatim (default v1 path,
  post-ready-line derivation, metric boundary), and no contradictory
  zero-schema-compilation claim returns in any phrasing.

MIT licensing is not permission to publish: flipping publish or removing
`private: true` requires an explicit owner publication decision, and this
guard must be updated in the same change that records it.
"""
import json
import pathlib
import re
import sys
import tomllib

REPOSITORY = "https://github.com/ther12k/velqu"
# Owner-approved npm inventory (OD-010, beta.2): exactly these eight
# packages may be publishable; the four internal packages must remain
# `private: true`. Moving a package between lists is a publication
# decision and must update this inventory in the same change.
PUBLISHABLE_NPM = frozenset({
    "@velqu/browser-pglite",
    "@velqu/browser-runtime",
    "@velqu/cli",
    "@velqu/compiler",
    "@velqu/contract",
    "@velqu/core",
    "@velqu/schema",
    "@velqu/treaty",
})
INTERNAL_NPM = frozenset({
    "@velqu/capability-auth-jwt",
    "@velqu/capability-postgres",
    "@velqu/publishing",
    "@velqu/testing",
})
STALE = [
    "UNLICENSED-BEFORE-OWNER-DECISION",
    "private-until-owner-decision",
    "npm packages are private",
    "License selection is an open owner decision",
]

# Canonical scoped startup disclosure (#1428). Every claim doc must carry
# this sentence verbatim (whitespace/backticks normalized): it scopes the
# claim to the default v1 path, discloses the post-ready-line derivation,
# and fixes the metric boundary, so scattered keywords cannot pass.
CANONICAL_STARTUP_DISCLOSURE = (
    "Canonical startup disclosure (#1428): on the default v1 load path, "
    "schema codec tables (decoder/encoder programs) are derived from the "
    "pack's SchemaIr at startup after the ready line; \"startup\" means "
    "process start to first accepted request, and startupMs covers "
    "recorded stages only and excludes that post-ready-line derivation."
)
# Contradictory zero-schema-compilation claims, any phrasing. A match is
# only honest when the same sentence frames it as a target/not-claimed
# (see _TARGET_FRAMING); otherwise it contradicts the disclosure above.
_CONTRADICTORY_CLAIMS = [
    re.compile(r"\b(zero|no|never|without)\b[^.;]{0,80}\bschema\b[^.;]{0,60}\b(compil\w*|deriv\w*)"),
    re.compile(r"\bschema\b[^.;]{0,60}\b(compil\w*|deriv\w*)\b[^.;]{0,40}\b(zero|none|never|not performed|does not happen)\b"),
    re.compile(r"\b(startup|boot)\b[^.;]{0,40}\b(compiles|derives)\b[^.;]{0,20}\b(no|zero|never)\b[^.;]{0,30}\bschema"),
    re.compile(r"\bschemas?\b[^.;]{0,40}\b(are|is)\s+not\s+(compiled|derived)\b"),
    re.compile(r"\bno\s+compilation\s+of\s+schemas?\b"),
    re.compile(r"\b(never|does not|doesn't|will not|won't)\b[^.;]{0,30}\b(compil\w*|deriv\w*)\b[^.;]{0,40}\bschema"),
]
_TARGET_FRAMING = (
    "target", "awaits", "pending", "not a current claim", "not claimed",
    "not met", "violated", "contrary", "not yet",
)


def _normalized(text: str) -> str:
    return " ".join(text.replace("`", "").split()).lower()


def _contradictory_claims(text: str) -> list[str]:
    hits = []
    for sentence in re.split(r"(?<=[.;])\s+", _normalized(text)):
        if any(frame in sentence for frame in _TARGET_FRAMING):
            continue
        if any(pattern.search(sentence) for pattern in _CONTRADICTORY_CLAIMS):
            hits.append(sentence.strip())
    return hits


def check(root: pathlib.Path) -> list[str]:
    errors: list[str] = []
    license_text = (root / "LICENSE").read_text() if (root / "LICENSE").exists() else ""
    if not license_text.startswith("MIT License"):
        errors.append("LICENSE must be the MIT License text (OD-004)")

    cargo = tomllib.loads((root / "Cargo.toml").read_text())
    wp = cargo.get("workspace", {}).get("package", {})
    if wp.get("license") != "MIT":
        errors.append(f"workspace.package.license must be MIT, got {wp.get('license')!r}")
    if wp.get("repository") != REPOSITORY:
        errors.append(f"workspace.package.repository must be {REPOSITORY}, got {wp.get('repository')!r}")
    if wp.get("publish") is not False:
        errors.append("workspace.package.publish must be false (D4 fail-closed default)")

    # Bind the Cargo check to workspace.members (the authoritative list),
    # not to a directory glob: a member without a manifest, a duplicated
    # member, or a crate manifest outside the member list all fail.
    members = cargo.get("workspace", {}).get("members")
    if not isinstance(members, list) or not members:
        errors.append("workspace.members must be a non-empty list")
        members = []
    member_manifests: set[pathlib.Path] = set()
    for member in members:
        # Member entries may be literal paths or globs (Cargo semantics).
        matched = sorted(root.glob(f"{member}/Cargo.toml")) if any(c in member for c in "*?[") \
            else [root / member / "Cargo.toml"]
        if not matched:
            errors.append(f"workspace member {member!r} matches no crate manifest")
        for manifest in matched:
            if manifest in member_manifests:
                errors.append(f"workspace member {member!r} duplicates {manifest.relative_to(root)}")
            member_manifests.add(manifest)
    for manifest in sorted(root.glob("crates/*/Cargo.toml")):
        if manifest not in member_manifests:
            errors.append(
                f"{manifest.relative_to(root)}: crate is not in workspace.members; "
                "add it there or remove it (unbound crates escape this guard)"
            )
    for manifest in sorted(member_manifests):
        if not manifest.exists():
            errors.append(f"{manifest.relative_to(root)}: workspace member manifest is missing")
            continue
        pkg = tomllib.loads(manifest.read_text()).get("package", {})
        for field in ("license", "repository", "publish"):
            value = pkg.get(field)
            if not (isinstance(value, dict) and value.get("workspace") is True):
                errors.append(f"{manifest.relative_to(root)}: {field} must inherit workspace value")

    # npm status is checked against the explicit inventory, never inferred
    # from the current `private` flag: flipping an internal package to
    # publishable (or a publishable one to private, or adding an unknown
    # package) is rejected until the inventory itself is owner-updated.
    seen: dict[str, pathlib.Path] = {}
    for manifest in sorted(root.glob("packages/*/package.json")):
        data = json.loads(manifest.read_text())
        name = data.get("name")
        rel = manifest.relative_to(root)
        if not isinstance(name, str) or not name:
            errors.append(f"{rel}: package.json must carry a name")
            continue
        if name in seen:
            errors.append(f"{rel}: duplicate package name {name!r} (also {seen[name].relative_to(root)})")
            continue
        seen[name] = manifest
        if name in INTERNAL_NPM:
            if data.get("private") is not True:
                errors.append(
                    f"{rel}: internal package {name} must stay private: true; "
                    "publishing it requires an owner decision updating INTERNAL_NPM"
                )
        elif name in PUBLISHABLE_NPM:
            if data.get("private", False):
                errors.append(f"{rel}: publishable package {name} must not be private")
            if data.get("license") != "MIT":
                errors.append(f"{rel}: publishable package must carry license MIT")
        else:
            errors.append(
                f"{rel}: package {name!r} is not in the owner-approved npm inventory; "
                "classify it in PUBLISHABLE_NPM or INTERNAL_NPM before it can pass"
            )
    for name in sorted((PUBLISHABLE_NPM | INTERNAL_NPM) - seen.keys()):
        errors.append(f"npm inventory package {name} has no packages/*/package.json")

    limitations = root / "docs/beta/KNOWN-LIMITATIONS.md"
    if limitations.exists():
        text = limitations.read_text()
        for stale in STALE:
            if stale in text:
                errors.append(f"KNOWN-LIMITATIONS.md contains stale wording: {stale!r}")

    # Narrowed startup claim (#1428): codec tables ARE derived at startup
    # on the default v1 path. Each claim doc must carry the canonical
    # scoped disclosure verbatim (default v1, post-ready derivation,
    # metric boundary) -- scattered keywords do not pass -- and no doc
    # may contradict it with a zero-schema-compilation claim in any
    # phrasing (target/not-claimed framing excepted).
    canonical = _normalized(CANONICAL_STARTUP_DISCLOSURE)
    for rel in ("AGENTS.md", "docs/beta/ARCHITECTURE.md", "docs/beta/KNOWN-LIMITATIONS.md"):
        doc = root / rel
        if not doc.exists():
            errors.append(f"{rel}: missing; startup-claim guard cannot verify it")
            continue
        text = doc.read_text()
        if canonical not in _normalized(text):
            errors.append(
                f"{rel}: must carry the canonical scoped startup disclosure "
                "verbatim (default v1 path, post-ready-line derivation, "
                "startupMs metric boundary) (#1428)"
            )
        for hit in _contradictory_claims(text):
            errors.append(
                f"{rel}: contradictory zero-schema-compilation claim "
                f"{hit!r}; codec derivation at startup must stay "
                "disclosed (#1428)"
            )
    return errors


def main() -> int:
    root = pathlib.Path(sys.argv[1]) if len(sys.argv) > 1 else pathlib.Path(__file__).resolve().parent.parent
    errors = check(root)
    if errors:
        for error in errors:
            print(f"FAIL: {error}")
        return 1
    print("metadata consistency: PASS (MIT, publish=false, npm beta posture)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
