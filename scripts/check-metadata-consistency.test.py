#!/usr/bin/env python3
"""Regression tests for check-metadata-consistency.py (offline, temp trees)."""
import importlib.util
import json
import pathlib
import tempfile
import unittest

spec = importlib.util.spec_from_file_location(
    "guard", pathlib.Path(__file__).with_name("check-metadata-consistency.py")
)
guard = importlib.util.module_from_spec(spec)
spec.loader.exec_module(guard)


def make_tree(root: pathlib.Path, publish: bool = False, stale: bool = False) -> None:
    (root / "LICENSE").write_text("MIT License\n\nCopyright\n")
    (root / "Cargo.toml").write_text(
        '[workspace]\nmembers = ["crates/a"]\n\n[workspace.package]\n'
        f'license = "MIT"\nrepository = "{guard.REPOSITORY}"\npublish = {str(publish).lower()}\n'
    )
    crate = root / "crates/a"
    crate.mkdir(parents=True)
    (crate / "Cargo.toml").write_text(
        '[package]\nname = "a"\nlicense.workspace = true\n'
        "repository.workspace = true\npublish.workspace = true\n"
    )
    for name in sorted(guard.PUBLISHABLE_NPM):
        pkg = root / "packages" / name.removeprefix("@velqu/")
        pkg.mkdir(parents=True)
        (pkg / "package.json").write_text(json.dumps({"name": name, "license": "MIT"}))
    for name in sorted(guard.INTERNAL_NPM):
        pkg = root / "packages" / name.removeprefix("@velqu/")
        pkg.mkdir(parents=True)
        (pkg / "package.json").write_text(json.dumps({"name": name, "private": True}))
    docs = root / "docs/beta"
    docs.mkdir(parents=True)
    claim = guard.CANONICAL_STARTUP_DISCLOSURE + "\n"
    (docs / "KNOWN-LIMITATIONS.md").write_text(
        ("npm packages are private\n" if stale else "npm beta is published\n") + claim
    )
    (docs / "ARCHITECTURE.md").write_text(claim)
    (root / "AGENTS.md").write_text(claim)


class GuardTest(unittest.TestCase):
    def test_consistent_tree_passes(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            make_tree(root)
            self.assertEqual(guard.check(root), [])

    def test_publish_true_fails_closed(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            make_tree(root, publish=True)
            self.assertTrue(any("publish" in e for e in guard.check(root)))

    def test_internal_private_flip_fails(self):
        # Dot PR #1449 P2: removing private:true from an internal package
        # must be rejected against the inventory, not silently accepted
        # as a new publishable package.
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            make_tree(root)
            manifest = root / "packages/testing/package.json"
            manifest.write_text(json.dumps({"name": "@velqu/testing", "license": "MIT"}))
            errors = guard.check(root)
            self.assertTrue(any("@velqu/testing" in e and "private" in e for e in errors), errors)

    def test_unknown_package_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            make_tree(root)
            pkg = root / "packages/surprise"
            pkg.mkdir(parents=True)
            (pkg / "package.json").write_text(
                json.dumps({"name": "@velqu/surprise", "license": "MIT"})
            )
            self.assertTrue(any("inventory" in e for e in guard.check(root)))

    def test_crate_outside_workspace_members_fails(self):
        # Dot PR #1449 P3: Cargo check is bound to workspace.members, so a
        # crate manifest outside that list cannot escape the guard.
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            make_tree(root)
            extra = root / "crates/extra"
            extra.mkdir(parents=True)
            (extra / "Cargo.toml").write_text(
                '[package]\nname = "extra"\nlicense.workspace = true\n'
                "repository.workspace = true\npublish.workspace = true\n"
            )
            self.assertTrue(any("workspace.members" in e for e in guard.check(root)))

    def test_missing_workspace_member_manifest_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            make_tree(root)
            (root / "crates/a/Cargo.toml").unlink()
            self.assertTrue(any("missing" in e for e in guard.check(root)))

    def test_zero_schema_compilation_claim_fails(self):
        # #1428: re-claiming zero schema compilation in any claim doc
        # must fail closed; codec derivation stays disclosed.
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            make_tree(root)
            agents = root / "AGENTS.md"
            agents.write_text(
                agents.read_text()
                + "zero route/schema/OpenAPI/plugin compilation\n"
            )
            errors = guard.check(root)
            self.assertTrue(any("contradictory" in e for e in errors), errors)

    def test_rephrased_contradictory_claims_fail(self):
        # Dot #1438 P2: banning only the old exact sentence let a
        # rephrased zero-schema claim pass. Every phrasing below
        # contradicts the canonical disclosure and must fail closed,
        # even with the canonical disclosure still present.
        rephrasings = [
            "Production startup never compiles schemas.\n",
            "No schema compilation happens at startup.\n",
            "Schemas are not compiled at startup.\n",
            "Startup compiles no schemas on any path.\n",
            "Schema compilation at startup: zero.\n",
            "The runtime boots without schema derivation.\n",
            "There is no compilation of schemas during startup.\n",
        ]
        for claim in rephrasings:
            with self.subTest(claim=claim.strip()):
                with tempfile.TemporaryDirectory() as tmp:
                    root = pathlib.Path(tmp)
                    make_tree(root)
                    agents = root / "AGENTS.md"
                    agents.write_text(agents.read_text() + claim)
                    errors = guard.check(root)
                    self.assertTrue(
                        any("contradictory" in e for e in errors), errors
                    )

    def test_target_framed_zero_schema_sentence_passes(self):
        # The honest target framing is not a current claim.
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            make_tree(root)
            agents = root / "AGENTS.md"
            agents.write_text(
                agents.read_text()
                + "Zero schema compilation is a target pending precompiled "
                "tables, not a current claim.\n"
            )
            self.assertEqual(guard.check(root), [])

    def test_scattered_keywords_without_canonical_disclosure_fail(self):
        # Dot #1438 P2: unrelated phrases anywhere in the doc used to
        # pass. The canonical scoped disclosure must appear verbatim
        # (default v1, post-ready derivation, metric boundary).
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            make_tree(root)
            (root / "docs/beta/ARCHITECTURE.md").write_text(
                "codec tables exist. first accepted request is fast.\n"
            )
            errors = guard.check(root)
            self.assertTrue(
                any("ARCHITECTURE" in e and "canonical" in e for e in errors),
                errors,
            )

    def test_canonical_disclosure_required_in_each_doc(self):
        for rel in ("AGENTS.md", "docs/beta/ARCHITECTURE.md",
                    "docs/beta/KNOWN-LIMITATIONS.md"):
            with self.subTest(rel=rel):
                with tempfile.TemporaryDirectory() as tmp:
                    root = pathlib.Path(tmp)
                    make_tree(root)
                    (root / rel).write_text("startup is fast\n")
                    errors = guard.check(root)
                    self.assertTrue(
                        any(rel in e and "canonical" in e for e in errors),
                        errors,
                    )

    def test_stale_limitations_wording_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            make_tree(root, stale=True)
            self.assertTrue(any("stale" in e for e in guard.check(root)))


if __name__ == "__main__":
    unittest.main()
