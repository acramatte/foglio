#!/usr/bin/env python3
"""Verify the complete release asset set and emit canonical SHA256SUMS."""
import argparse
import hashlib
from pathlib import Path
import re


def expected_assets(version):
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version):
        raise ValueError("expected a stable X.Y.Z version")
    return {
        f"Foglio_{version}_amd64.deb",
        f"Foglio_{version}_aarch64.dmg",
        f"Foglio_{version}_x64.dmg",
        f"foglio-notes-v{version}-linux-x86_64.tar.gz",
        f"foglio-notes-v{version}-darwin-aarch64.tar.gz",
        f"foglio-notes-v{version}-darwin-x86_64.tar.gz",
        "install.sh",
    }


def verify(directory, version):
    expected = expected_assets(version)
    entries = {path.name: path for path in directory.iterdir()}
    if set(entries) != expected:
        raise ValueError(
            f"missing assets: {sorted(expected - entries.keys())}; "
            f"unexpected assets: {sorted(entries.keys() - expected)}"
        )
    for path in entries.values():
        if path.is_symlink() or not path.is_file() or path.stat().st_size == 0:
            raise ValueError(f"asset must be a nonempty regular file: {path.name}")


def write_checksums(directory, version, output=None):
    verify(directory, version)
    lines = []
    for name in sorted(expected_assets(version)):
        digest = hashlib.sha256((directory / name).read_bytes()).hexdigest()
        lines.append(f"{digest}  {name}\n")
    target = output if output is not None else directory / "SHA256SUMS"
    target.write_text("".join(lines), encoding="utf-8")
    return target


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("version")
    parser.add_argument(
        "--write-checksums",
        action="store_true",
        help="Write canonical SHA256SUMS into directory after verification succeeds.",
    )
    args = parser.parse_args()
    if args.write_checksums:
        write_checksums(args.directory, args.version)
    else:
        verify(args.directory, args.version)
    print("PASS: complete seven-asset release set")


if __name__ == "__main__":
    main()
