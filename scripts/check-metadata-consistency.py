#!/usr/bin/env python3
"""Offline metadata consistency guard (Packet 6, D4 fail-closed default).

Asserts, without any network/registry access:
- root LICENSE is MIT and workspace.package carries license=MIT,
  the canonical repository, and publish=false;
- every workspace crate inherits license/repository/publish;
- publishable npm packages carry license=MIT (private ones stay private);
- KNOWN-LIMITATIONS carries no stale pre-decision wording.

MIT licensing is not permission to publish: flipping publish or removing
`private: true` requires an explicit owner publication decision, and this
guard must be updated in the same change that records it.
"""
import json
import pathlib
import sys
import tomllib

REPOSITORY = "https://github.com/ther12k/velqu"
STALE = [
    "UNLICENSED-BEFORE-OWNER-DECISION",
    "private-until-owner-decision",
    "npm packages are private",
    "License selection is an open owner decision",
]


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

    for manifest in sorted(root.glob("crates/*/Cargo.toml")):
        pkg = tomllib.loads(manifest.read_text()).get("package", {})
        for field in ("license", "repository", "publish"):
            value = pkg.get(field)
            if not (isinstance(value, dict) and value.get("workspace") is True):
                errors.append(f"{manifest.relative_to(root)}: {field} must inherit workspace value")

    for manifest in sorted(root.glob("packages/*/package.json")):
        data = json.loads(manifest.read_text())
        if not data.get("private", False) and data.get("license") != "MIT":
            errors.append(f"{manifest.relative_to(root)}: publishable package must carry license MIT")

    limitations = root / "docs/beta/KNOWN-LIMITATIONS.md"
    if limitations.exists():
        text = limitations.read_text()
        for stale in STALE:
            if stale in text:
                errors.append(f"KNOWN-LIMITATIONS.md contains stale wording: {stale!r}")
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
