#!/usr/bin/env python3
"""Run scripts/install.sh against a fake release served over local HTTP.

The server mimics GitHub: /releases/latest redirects to /releases/tag/v<latest>
and assets are under /releases/download/v<version>/. The script runs with real
curl and tar but a restricted PATH: `uname` reports Linux x86_64 so the test is
host-independent, and `minisign` is absent unless a test adds a shim for it.
"""
import hashlib
import http.server
import io
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import threading
import unittest

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/install.sh"
RELEASE_KEY = (ROOT / "docs/foglio-release.pub").read_text().splitlines()[1]
ASSET = "foglio-notes-v{}-linux-x86_64.tar.gz"
TOOLS = ["sh", "curl", "tar", "gzip", "awk", "cut", "mv", "ln", "mkdir", "mktemp", "rm"]


class Release(http.server.BaseHTTPRequestHandler):
    files = {}
    latest = None

    def log_message(self, *args):
        pass

    def answer(self, body):
        if self.path == "/releases/latest" and Release.latest:
            self.send_response(302)
            self.send_header("Location", f"/releases/tag/v{Release.latest}")
            self.end_headers()
            return
        if self.path.startswith("/releases/tag/"):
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


def publish(version, reported=None, checksum=None, listed=True):
    """Serve a release of `version` whose notes prints `reported`."""
    data = archive(reported or f"notes {version}")
    digest = checksum or hashlib.sha256(data).hexdigest()
    sums = f"{'0' * 64}  Foglio_{version}_amd64.deb\n"
    if listed:
        sums += f"{digest}  {ASSET.format(version)}\n"
    base = f"/releases/download/v{version}/"
    Release.files.update({
        base + ASSET.format(version): data,
        base + "SHA256SUMS": sums.encode(),
        base + "SHA256SUMS.minisig": b"untrusted comment: not a release signature\n",
    })


class InstallScript(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Release)
        threading.Thread(target=cls.server.serve_forever, daemon=True).start()
        cls.addClassCleanup(cls.server.server_close)
        cls.addClassCleanup(cls.server.shutdown)

    def setUp(self):
        Release.files, Release.latest = {}, None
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
        # install.sh uses sha256sum, or shasum where only that exists (macOS).
        digest = shutil.which("sha256sum") or shutil.which("shasum")
        self.assertIsNotNone(digest, "sha256sum or shasum is required to run install.sh")
        (self.tools / Path(digest).name).symlink_to(digest)
        self.shim("uname", 'case "$1" in -s) echo Linux ;; -m) echo x86_64 ;; esac')

    def shim(self, name, body):
        path = self.tools / name
        path.unlink(missing_ok=True)
        path.write_text(f"#!/bin/sh\n{body}\n")
        path.chmod(0o755)

    def install(self, version=None, path=None):
        env = {
            "HOME": str(self.home),
            "PATH": path or str(self.tools),
            "FOGLIO_RELEASES_URL": f"http://127.0.0.1:{self.server.server_port}/releases",
        }
        if version:
            env["FOGLIO_VERSION"] = version
        return subprocess.run(["sh", str(SCRIPT)], env=env, capture_output=True, text=True, timeout=60)

    def assertInstalled(self, result, version):
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(os.readlink(self.opt / "current"), version)
        self.assertEqual(os.readlink(self.link), str(self.opt / "current/notes"))
        out = subprocess.run([str(self.link), "--version"], capture_output=True, text=True)
        self.assertEqual(out.stdout.strip(), f"notes {version}")
        self.assertEqual(sorted(p.name for p in (self.opt / version).iterdir()), ["LICENSE", "README.md", "notes"])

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

    def test_fresh_install_follows_the_latest_redirect(self):
        publish("9.9.9")
        Release.latest = "9.9.9"
        result = self.install()
        self.assertInstalled(result, "9.9.9")
        self.assertIn("checking the checksum only", result.stdout)
        self.assertIn("to your PATH", result.stdout)
        self.assertEqual(self.entries(), ["9.9.9", "current"])

    def test_upgrade_keeps_the_previous_release_and_prunes_older_ones(self):
        for version in ("9.9.7", "9.9.8", "9.9.9"):
            publish(version)
            self.assertInstalled(self.install(version), version)
        self.assertEqual(self.entries(), ["9.9.8", "9.9.9", "current"])
        # Reinstalling the active release keeps the rollback copy and other names.
        (self.opt / "notes-data").mkdir()
        self.assertInstalled(self.install("9.9.9"), "9.9.9")
        self.assertEqual(self.entries(), ["9.9.8", "9.9.9", "current", "notes-data"])

    def test_rollback_links_spelled_other_ways_keep_their_release(self):
        for version in ("9.9.7", "9.9.8"):
            publish(version)
            self.assertInstalled(self.install(version), version)
        # How a hand rollback might spell the link: tab completion adds a slash.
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
        result = subprocess.run(["sh", str(SCRIPT)], cwd=work, env=env, capture_output=True, text=True, timeout=60)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(os.readlink(work / "bin/notes"), str(work / "opt/current/notes"))
        out = subprocess.run([str(work / "bin/notes"), "--version"], capture_output=True, text=True)
        self.assertEqual(out.stdout.strip(), "notes 9.9.9")

    def test_a_dangling_link_at_the_version_is_replaced(self):
        publish("9.9.9")
        self.opt.mkdir(parents=True)
        os.symlink("missing", self.opt / "9.9.9")
        self.assertInstalled(self.install("9.9.9"), "9.9.9")

    def test_a_current_that_cannot_be_repointed_stops_before_anything_else_changes(self):
        publish("9.9.8")
        publish("9.9.9")
        self.assertInstalled(self.install("9.9.8"), "9.9.8")
        os.remove(self.opt / "current")
        (self.opt / "current").mkdir()
        (self.opt / "current/keep").write_text("x")
        before = os.readlink(self.link)
        result = self.install("9.9.9")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("current", result.stderr)
        self.assertNotIn("Usage", result.stdout + result.stderr)
        self.assertEqual(os.readlink(self.link), before)
        self.assertTrue((self.opt / "9.9.8").is_dir())

    def test_a_standalone_notes_is_replaced_by_the_link(self):
        publish("9.9.9")
        self.link.parent.mkdir(parents=True)
        self.link.write_text("hand-copied binary")
        result = self.install("9.9.9")
        self.assertInstalled(result, "9.9.9")
        self.assertIn("Replacing the standalone", result.stdout)

    def test_bad_downloads_never_change_the_active_release(self):
        publish("9.9.8")
        self.assertInstalled(self.install("9.9.8"), "9.9.8")
        publish("9.9.9", checksum="f" * 64)
        self.assertRefused(self.install("9.9.9"), "does not match its checksum", "9.9.8")
        publish("9.9.9", listed=False)
        self.assertRefused(self.install("9.9.9"), "does not list", "9.9.8")
        publish("9.9.9", reported="notes 9.9.7")
        self.assertRefused(self.install("9.9.9"), "expected 'notes 9.9.9'", "9.9.8")
        self.assertRefused(self.install("9.9.10"), "could not download", "9.9.8")
        self.assertRefused(self.install("9.9.9; rm -rf /"), "not a release version", "9.9.8")
        self.assertEqual(self.entries(), ["9.9.8", "current"])

    def test_minisign_must_accept_the_release_key_signature(self):
        publish("9.9.9")
        calls = self.base / "minisign-calls"
        self.shim("minisign", f'printf "%s\\n" "$@" >> "{calls}"; exit 1')
        self.assertRefused(self.install("9.9.9"), "valid release signature", None)
        args = calls.read_text().splitlines()
        self.assertEqual(args[args.index("-P") + 1], RELEASE_KEY)
        self.assertTrue(args[args.index("-Vqm") + 1].endswith("/SHA256SUMS"))
        self.shim("minisign", "exit 0")
        result = self.install("9.9.9")
        self.assertInstalled(result, "9.9.9")
        self.assertIn("Verified the release signature.", result.stdout)

    @unittest.skipUnless(shutil.which("minisign"), "minisign is not installed")
    def test_real_minisign_refuses_a_signature_not_made_by_the_release_key(self):
        publish("9.9.9")
        (self.tools / "minisign").symlink_to(shutil.which("minisign"))
        self.assertRefused(self.install("9.9.9"), "valid release signature", None)


if __name__ == "__main__":
    unittest.main(verbosity=2)
