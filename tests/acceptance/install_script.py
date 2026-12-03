#!/usr/bin/env python3
"""Run scripts/install.sh against a fake release served over local HTTP."""
import hashlib
import http.server
import io
import os
from pathlib import Path
import platform as host_platform
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import unittest

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/install.sh"
RELEASE_KEY = (ROOT / "docs/foglio-release.pub").read_text(encoding="utf-8").splitlines()[1]
ASSET = "foglio-notes-v{}-{}.tar.gz"
TOOLS = ["sh", "curl", "tar", "gzip", "awk", "cut", "mv", "ln", "mkdir", "mktemp", "rm"]


class Release(http.server.BaseHTTPRequestHandler):
    files = {}
    latest_location = None

    def log_message(self, *args):
        pass

    def answer(self, body):
        if self.path == "/releases/latest" and Release.latest_location:
            self.send_response(302)
            self.send_header("Location", Release.latest_location)
            self.end_headers()
            return
        if self.path.startswith("/releases/tag/") or self.path == "/releases":
            data = b"release page"
        elif self.path in Release.files:
            data = Release.files[self.path]
        else:
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        if body:
            self.wfile.write(data)

    def do_GET(self):
        self.answer(True)

    def do_HEAD(self):
        self.answer(False)


def archive(reported):
    out = io.BytesIO()
    with tarfile.open(fileobj=out, mode="w:gz") as tar:
        for name, data, mode in [
            ("notes", f"#!/bin/sh\necho '{reported}'\n".encode(), 0o755),
            ("README.md", b"readme\n", 0o644),
            ("LICENSE", b"license\n", 0o644),
        ]:
            info = tarfile.TarInfo(name)
            info.size, info.mode = len(data), mode
            tar.addfile(info, io.BytesIO(data))
    return out.getvalue()


def publish(version, reported=None, checksum=None, listed=True, target_platform=None, extra_sums=""):
    target_platform = target_platform or TARGET
    data = archive(reported or f"notes {version}")
    digest = checksum if checksum is not None else hashlib.sha256(data).hexdigest()
    asset_name = ASSET.format(version, target_platform)
    sums = f"{'0' * 64}  Foglio_{version}_amd64.deb\n"
    if listed:
        sums += f"{digest}  {asset_name}\n"
    sums += extra_sums
    base = f"/releases/download/v{version}/"
    Release.files.update({
        base + asset_name: data,
        base + "SHA256SUMS": sums.encode(),
        base + "SHA256SUMS.minisig": b"untrusted comment: not a release signature\n",
    })


def native_target_platform():
    key = (host_platform.system(), host_platform.machine())
    return {
        ("Linux", "x86_64"): "linux-x86_64",
        ("Darwin", "arm64"): "darwin-aarch64",
        ("Darwin", "x86_64"): "darwin-x86_64",
    }.get(key)


# The fake `uname` reports the host's own platform where it has a prebuilt CLI,
# so install.sh picks the link-replacing `mv` flag that host's `mv` supports
# (GNU -T, BSD -h). Other hosts pretend to be Linux x86_64.
TARGET = native_target_platform() or "linux-x86_64"
UNAME = {
    "linux-x86_64": ("Linux", "x86_64"),
    "darwin-aarch64": ("Darwin", "arm64"),
    "darwin-x86_64": ("Darwin", "x86_64"),
}[TARGET]


class InstallScript(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Release)
        threading.Thread(target=cls.server.serve_forever, daemon=True).start()
        cls.addClassCleanup(cls.server.server_close)
        cls.addClassCleanup(cls.server.shutdown)

    def setUp(self):
        Release.files, Release.latest_location = {}, None
        temp = tempfile.TemporaryDirectory(prefix="foglio-install-")
        self.addCleanup(temp.cleanup)
        self.base = Path(temp.name)
        self.home = self.base / "home"
        self.opt = self.home / ".local/opt/foglio"
        self.link = self.home / ".local/bin/notes"
        self.tools = self.base / "tools"
        self.tools.mkdir()
        for tool in TOOLS:
            path = shutil.which(tool)
            self.assertIsNotNone(path, f"{tool} is required to run install.sh")
            (self.tools / tool).symlink_to(path)
        digest = shutil.which("sha256sum") or shutil.which("shasum")
        self.assertIsNotNone(digest, "sha256sum or shasum is required to run install.sh")
        (self.tools / Path(digest).name).symlink_to(digest)
        self.shim("uname", f'case "$1" in -s) echo {UNAME[0]} ;; -m) echo {UNAME[1]} ;; esac')

    def shim(self, name, body):
        path = self.tools / name
        path.unlink(missing_ok=True)
        path.write_text(f"#!/bin/sh\n{body}\n", encoding="utf-8")
        path.chmod(0o755)

    def install(self, version=None, path=None, script=None):
        env = {
            "HOME": str(self.home),
            "PATH": path or str(self.tools),
            "FOGLIO_RELEASES_URL": f"http://127.0.0.1:{self.server.server_port}/releases",
        }
        if version is not None:
            env["FOGLIO_VERSION"] = version
        return subprocess.run(
            ["sh", str(script or SCRIPT)],
            env=env,
            capture_output=True,
            text=True,
            timeout=60,
        )

    def assertInstalled(self, result, version):
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(os.readlink(self.opt / "current"), version)
        self.assertEqual(os.readlink(self.link), str(self.opt.resolve() / "current/notes"))
        out = subprocess.run([str(self.link), "--version"], capture_output=True, text=True)
        self.assertEqual(out.stdout.strip(), f"notes {version}")
        self.assertEqual(
            sorted(p.name for p in (self.opt / version).iterdir()),
            ["LICENSE", "README.md", "notes"],
        )

    def assertRefused(self, result, message, active):
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(message, result.stderr)
        if active is None:
            self.assertFalse((self.opt / "current").exists())
        else:
            self.assertEqual(os.readlink(self.opt / "current"), active)
        self.assertEqual([p.name for p in self.opt.glob(".install-*")], [])

    def entries(self):
        return sorted(p.name for p in self.opt.iterdir())

    def test_embedded_public_key_matches_release_pub(self):
        match = re.search(r'^PUBLIC_KEY="([^"]+)"$', SCRIPT.read_text(encoding="utf-8"), re.MULTILINE)
        self.assertIsNotNone(match)
        self.assertEqual(match.group(1), RELEASE_KEY)

    def test_fresh_install_follows_the_latest_redirect_and_rejects_untagged_redirects(self):
        Release.latest_location = "/releases"
        self.assertRefused(self.install(), "could not resolve a vX.Y.Z tag", None)

        publish("9.9.9")
        Release.latest_location = "/releases/tag/v9.9.9"
        result = self.install()
        self.assertInstalled(result, "9.9.9")
        self.assertIn("checking the checksum only", result.stdout)
        self.assertIn("to your PATH", result.stdout)
        self.assertEqual(self.entries(), ["9.9.9", "current"])

    def test_upgrade_keeps_the_previous_release_and_prunes_only_older_xyz_releases(self):
        for version in ("9.9.7", "9.9.8", "9.9.9"):
            publish(version)
            self.assertInstalled(self.install(version), version)
        self.assertEqual(self.entries(), ["9.9.8", "9.9.9", "current"])
        (self.opt / "notes-data").mkdir()
        (self.opt / "2026").mkdir()
        (self.opt / "...").mkdir()
        publish("9.9.10")
        self.assertInstalled(self.install("9.9.10"), "9.9.10")
        self.assertEqual(
            self.entries(),
            ["...", "2026", "9.9.10", "9.9.9", "current", "notes-data"],
        )
        self.assertInstalled(self.install("9.9.10"), "9.9.10")
        self.assertEqual(
            self.entries(),
            ["...", "2026", "9.9.10", "9.9.9", "current", "notes-data"],
        )

    def test_rollback_links_spelled_other_ways_keep_their_release(self):
        for version in ("9.9.7", "9.9.8"):
            publish(version)
            self.assertInstalled(self.install(version), version)
        for spelling in ("9.9.7/", "./9.9.7", str(self.opt / "9.9.7")):
            os.remove(self.opt / "current")
            os.symlink(spelling, self.opt / "current")
            self.assertInstalled(self.install("9.9.7"), "9.9.7")
            self.assertEqual(self.entries(), ["9.9.7", "9.9.8", "current"], spelling)
        os.remove(self.opt / "current")
        os.symlink("9.9.7/", self.opt / "current")
        publish("9.9.9")
        self.assertInstalled(self.install("9.9.9"), "9.9.9")
        self.assertEqual(self.entries(), ["9.9.7", "9.9.9", "current"])

    def test_relative_directories_are_resolved_from_where_it_runs(self):
        publish("9.9.9")
        work = self.base / "work"
        work.mkdir()
        env = {
            "HOME": str(self.home),
            "PATH": str(self.tools),
            "FOGLIO_RELEASES_URL": f"http://127.0.0.1:{self.server.server_port}/releases",
            "FOGLIO_VERSION": "9.9.9",
            "FOGLIO_HOME": "opt",
            "FOGLIO_BIN_DIR": "bin/",
        }
        result = subprocess.run(
            ["sh", str(SCRIPT)],
            cwd=work,
            env=env,
            capture_output=True,
            text=True,
            timeout=60,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(os.readlink(work / "bin/notes"), str((work / "opt").resolve() / "current/notes"))
        out = subprocess.run([str(work / "bin/notes"), "--version"], capture_output=True, text=True)
        self.assertEqual(out.stdout.strip(), "notes 9.9.9")

    def test_a_dangling_link_at_the_version_is_replaced(self):
        publish("9.9.9")
        self.opt.mkdir(parents=True)
        os.symlink("missing", self.opt / "9.9.9")
        self.assertInstalled(self.install("9.9.9"), "9.9.9")

    def test_a_current_that_cannot_be_repointed_restores_reinstall_and_stops(self):
        publish("9.9.8", reported="notes 9.9.8")
        publish("9.9.9")
        self.assertInstalled(self.install("9.9.8"), "9.9.8")
        marker = self.opt / "9.9.8/README.md"
        marker.write_text("keep-me\n", encoding="utf-8")

        os.remove(self.opt / "current")
        (self.opt / "current").mkdir()
        (self.opt / "current/keep").write_text("x", encoding="utf-8")
        before = os.readlink(self.link)

        for target_ver in ("9.9.9", "9.9.8"):
            result = self.install(target_ver)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("current", result.stderr)
            self.assertNotIn("Usage", result.stdout + result.stderr)
            self.assertEqual(os.readlink(self.link), before)
            self.assertFalse((self.opt / "current/current").exists())
            self.assertEqual(marker.read_text(encoding="utf-8"), "keep-me\n")

    def test_a_standalone_notes_is_replaced_by_the_link(self):
        publish("9.9.9")
        self.link.parent.mkdir(parents=True)
        self.link.write_text("hand-copied binary", encoding="utf-8")
        result = self.install("9.9.9")
        self.assertInstalled(result, "9.9.9")
        self.assertIn("Replacing the standalone", result.stdout)

    def test_bad_downloads_and_versions_never_change_the_active_release(self):
        publish("9.9.8")
        self.assertInstalled(self.install("9.9.8"), "9.9.8")
        publish("9.9.9", checksum="f" * 64)
        self.assertRefused(self.install("9.9.9"), "does not match its checksum", "9.9.8")
        publish("9.9.9", checksum="short")
        self.assertRefused(self.install("9.9.9"), "does not list", "9.9.8")
        publish("9.9.9", extra_sums=f"{'a' * 64}  {ASSET.format('9.9.9', TARGET)}\n")
        self.assertRefused(self.install("9.9.9"), "does not list", "9.9.8")
        publish("9.9.9", listed=False)
        self.assertRefused(self.install("9.9.9"), "does not list", "9.9.8")
        publish("9.9.9", reported="notes 9.9.7")
        self.assertRefused(self.install("9.9.9"), "expected 'notes 9.9.9'", "9.9.8")
        self.assertRefused(self.install("9.9.10"), "could not download", "9.9.8")
        for bad_version in ("9.9.9; rm -rf /", "1", "1.2", "1.2.3.4", "..."):
            self.assertRefused(self.install(bad_version), "not a release version", "9.9.8")
        self.assertEqual(self.entries(), ["9.9.8", "current"])

    def test_native_platform_tools_and_directory_guard(self):
        target = native_target_platform()
        if target is None:
            self.skipTest("host platform has no prebuilt CLI target")
        real_uname = shutil.which("uname")
        self.assertIsNotNone(real_uname)
        (self.tools / "uname").unlink()
        (self.tools / "uname").symlink_to(real_uname)

        publish("9.9.8", target_platform=target)
        publish("9.9.9", target_platform=target)
        self.assertInstalled(self.install("9.9.8"), "9.9.8")

        os.remove(self.opt / "current")
        (self.opt / "current").mkdir()
        result = self.install("9.9.9")
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse((self.opt / "current/current").exists())

    def test_minisign_must_accept_the_release_key_signature(self):
        publish("9.9.9")
        calls = self.base / "minisign-calls"
        self.shim("minisign", f'printf "%s\\n" "$@" >> "{calls}"; exit 1')
        self.assertRefused(self.install("9.9.9"), "valid release signature", None)
        args = calls.read_text(encoding="utf-8").splitlines()
        self.assertEqual(args[args.index("-P") + 1], RELEASE_KEY)
        self.assertTrue(args[args.index("-Vqm") + 1].endswith("/SHA256SUMS"))
        self.shim("minisign", "exit 0")
        result = self.install("9.9.9")
        self.assertInstalled(result, "9.9.9")
        self.assertIn("Verified the release signature.", result.stdout)

    def test_real_minisign_verifies_valid_signature_and_refuses_wrong_key(self):
        minisign = shutil.which("minisign")
        if minisign is None:
            if os.environ.get("CI") == "true" and sys.platform == "linux":
                self.fail("minisign must be installed in Linux CI")
            self.skipTest("minisign is not installed")

        (self.tools / "minisign").symlink_to(minisign)
        publish("9.9.9")
        self.assertRefused(self.install("9.9.9"), "valid release signature", None)

        pub = self.base / "test.pub"
        sec = self.base / "test.key"
        subprocess.run(
            [minisign, "-G", "-W", "-p", str(pub), "-s", str(sec)],
            check=True,
            capture_output=True,
        )
        sums_file = self.base / "SHA256SUMS"
        base_path = "/releases/download/v9.9.9/"
        sums_file.write_bytes(Release.files[base_path + "SHA256SUMS"])
        subprocess.run(
            [minisign, "-Sm", str(sums_file), "-s", str(sec)],
            check=True,
            capture_output=True,
        )
        Release.files[base_path + "SHA256SUMS.minisig"] = (self.base / "SHA256SUMS.minisig").read_bytes()

        # Valid Ed25519 signature under a foreign key must still be refused by unmodified install.sh.
        self.assertRefused(self.install("9.9.9"), "valid release signature", None)

        # Substituting the ephemeral public key proves install.sh's exact minisign CLI flags succeed.
        temp_key = pub.read_text(encoding="utf-8").splitlines()[1]
        custom_script = self.base / "install-custom-key.sh"
        custom_script.write_text(
            SCRIPT.read_text(encoding="utf-8").replace(RELEASE_KEY, temp_key, 1),
            encoding="utf-8",
        )
        result = self.install("9.9.9", script=custom_script)
        self.assertInstalled(result, "9.9.9")
        self.assertIn("Verified the release signature.", result.stdout)


if __name__ == "__main__":
    unittest.main(verbosity=2)
