Local-first Markdown document application: headless Rust core, filesystem CLI (`notes`), and Tauri desktop editor with guarded autosave.

**Supported platform: Linux x86_64 only** (Debian/amd64 package qualified on Ubuntu 24.04/26.04). macOS and Windows are unsupported.

## Artifacts

- `install.sh` — installs the `notes` CLI for your user, without root: `curl -fsSL https://github.com/acramatte/foglio/releases/latest/download/install.sh | sh`. It puts each release in `~/.local/opt/foglio/<version>` and links `~/.local/bin/notes`; `notes update` installs later releases the same way.
- `foglio-notes-vX.Y.Z-linux-x86_64.tar.gz` — CLI-only (`notes`) plus README and LICENSE, as `install.sh` downloads it.
- `Foglio_X.Y.Z_amd64.deb` — Debian package installing `/usr/bin/notes`, `/usr/bin/foglio-desktop` (Tauri desktop app), icon and desktop entry. Install with `sudo apt install ./Foglio_X.Y.Z_amd64.deb`.
- `Foglio_X.Y.Z_aarch64.dmg` / `Foglio_X.Y.Z_x64.dmg` — **unsigned, experimental** macOS desktop builds (Apple Silicon / Intel). Right-click → Open on first launch to bypass Gatekeeper. The macOS port is unqualified: filesystem guarantees were verified on Linux only, and macOS/Windows remain unsupported platforms (see below).
- `foglio-notes-vX.Y.Z-darwin-aarch64.tar.gz` / `-darwin-x86_64.tar.gz` — unsigned experimental macOS CLI builds.

## Known limitations

The v1 release gate is not complete. See the [Phase 7 evidence and open release gates](docs/phase7.md) for details:

- Performance budgets are undecided; measurements are available but not budgeted.
- Physical-display and assistive-technology qualification has not been performed.
- Actual second-device transfer acceptance is explicitly deferred/blocked.
- Local filesystems only; ACL-/xattr-bearing targets, ownership-changing replacements, symlinks and hard-link mutations are refused. Cooperative locks do not protect against arbitrary external-writer races.
- Markdown files are authoritative; the SQLite index is disposable and can be rebuilt with `notes reindex`.

## Verification

Pre-release CI runs the locked Rust/frontend checks and staged Debian/native WebKit acceptance. The tag workflow builds all platform artifacts, then a single publishing job verifies the complete asset set, signs the combined checksums and update manifest, and attests the builds before publishing.

Release assets carry build-provenance attestations: `gh attestation verify <file> --repo acramatte/foglio` proves a file was built by this repository's release workflow.

`SHA256SUMS` lists the checksum of every downloadable artifact and is signed with the release minisign key (`release.txt.minisig` signs `release.txt`, which names the release tag; the desktop app verifies it before showing a signed update notice). Verify a download with:

    minisign -Vm SHA256SUMS -p docs/foglio-release.pub
    shasum -a 256 -c SHA256SUMS
