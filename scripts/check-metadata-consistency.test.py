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
    pkg = root / "packages/core"
    pkg.mkdir(parents=True)
    (pkg / "package.json").write_text(json.dumps({"name": "@velqu/core", "license": "MIT"}))
    docs = root / "docs/beta"
    docs.mkdir(parents=True)
    (docs / "KNOWN-LIMITATIONS.md").write_text(
        "npm packages are private\n" if stale else "npm beta is published\n"
    )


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

    def test_stale_limitations_wording_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            make_tree(root, stale=True)
            self.assertTrue(any("stale" in e for e in guard.check(root)))


if __name__ == "__main__":
    unittest.main()
