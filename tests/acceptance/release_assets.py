#!/usr/bin/env python3
"""Deterministic asset-set guard tests; fixture bytes are not built artifacts."""
import fnmatch
import hashlib
import importlib.util
from pathlib import Path
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("release_assets", ROOT / "scripts/verify-release-assets.py")
assert spec is not None and spec.loader is not None
assets = importlib.util.module_from_spec(spec)
spec.loader.exec_module(assets)


def workflow_attestation_patterns():
    lines = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8").splitlines()
    patterns = []
    in_block = False
    indent = 0
    for line in lines:
        stripped = line.lstrip()
        if not in_block:
            if stripped == "subject-path: |":
                in_block = True
                indent = len(line) - len(stripped)
            continue
        if stripped and (len(line) - len(stripped)) <= indent:
            break
        if stripped:
            assert stripped.startswith("dist/"), stripped
            patterns.append(stripped.removeprefix("dist/"))
    assert patterns, "expected subject-path patterns in .github/workflows/release.yml"
    return patterns


class ReleaseAssets(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="foglio-release-assets-")
        self.addCleanup(self.temp.cleanup)
        self.directory = Path(self.temp.name)
        for name in assets.expected_assets("0.5.0"):
            (self.directory / name).write_bytes(f"fixture:{name}".encode())
        self.asset = self.directory / "Foglio_0.5.0_amd64.deb"

    def test_complete_set(self):
        assets.verify(self.directory, "0.5.0")

    def test_write_checksums_emits_canonical_sorted_manifest(self):
        sums_path = assets.write_checksums(self.directory, "0.5.0")
        self.assertEqual(sums_path, self.directory / "SHA256SUMS")
        parsed = {}
        names = []
        for line in sums_path.read_text(encoding="utf-8").splitlines():
            digest, name = line.split("  ", 1)
            names.append(name)
            parsed[name] = digest
        expected = sorted(assets.expected_assets("0.5.0"))
        self.assertEqual(names, expected)
        for name in expected:
            want = hashlib.sha256((self.directory / name).read_bytes()).hexdigest()
            self.assertEqual(parsed[name], want)

    def test_release_workflow_attestation_globs_cover_every_expected_asset_only(self):
        patterns = workflow_attestation_patterns()
        for name in assets.expected_assets("0.5.0"):
            self.assertTrue(
                any(fnmatch.fnmatchcase(name, p) for p in patterns),
                f"{name} is not covered by release.yml subject-path {patterns}",
            )
        for metadata_file in ("SHA256SUMS", "SHA256SUMS.minisig", "release.txt", "release.txt.minisig"):
            self.assertFalse(
                any(fnmatch.fnmatchcase(metadata_file, p) for p in patterns),
                f"{metadata_file} must not match release.yml subject-path {patterns}",
            )

    def test_missing_or_stale_asset(self):
        self.asset.unlink()
        with self.assertRaisesRegex(ValueError, "missing assets"):
            assets.verify(self.directory, "0.5.0")
        with self.assertRaisesRegex(ValueError, "missing assets"):
            assets.write_checksums(self.directory, "0.5.0")
        self.asset.write_bytes(b"fixture")
        (self.directory / "Foglio_0.4.0_amd64.deb").write_bytes(b"stale fixture")
        with self.assertRaisesRegex(ValueError, "unexpected assets"):
            assets.verify(self.directory, "0.5.0")

    def test_empty_directory_or_symlink_is_not_an_asset(self):
        self.asset.write_bytes(b"")
        with self.assertRaises(ValueError):
            assets.verify(self.directory, "0.5.0")
        self.asset.unlink()
        self.asset.mkdir()
        with self.assertRaises(ValueError):
            assets.verify(self.directory, "0.5.0")
        self.asset.rmdir()
        target = self.directory / "Foglio_0.5.0_x64.dmg"
        self.asset.symlink_to(target)
        with self.assertRaises(ValueError):
            assets.verify(self.directory, "0.5.0")

    def test_invalid_version(self):
        for version in ("v0.5.0", "0.5", "0.5.0-rc1", "../0.5.0"):
            with self.assertRaises(ValueError):
                assets.expected_assets(version)


if __name__ == "__main__":
    unittest.main(verbosity=2)
