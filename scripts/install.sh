#!/bin/sh
# Install the Foglio `notes` CLI for the current user, without root:
#
#   curl -fsSL https://github.com/acramatte/foglio/releases/latest/download/install.sh | sh
#
# Layout (each release in its own directory; `notes update` uses the same one):
#   ~/.local/opt/foglio/<version>/notes   the release's files
#   ~/.local/opt/foglio/current           symlink to the active <version>
#   ~/.local/bin/notes                    symlink to current/notes
#
# Environment: FOGLIO_VERSION (e.g. 0.6.1; default: latest release),
# FOGLIO_HOME (default ~/.local/opt/foglio), FOGLIO_BIN_DIR (default ~/.local/bin).
# FOGLIO_RELEASES_URL replaces the GitHub releases URL, e.g. for a test release.
#
# The archive is checked against the release's SHA256SUMS. When `minisign` is
# installed, SHA256SUMS must also carry the release signature; without it the
# checksum only catches corrupt or truncated downloads.
set -eu

REPO="https://github.com/acramatte/foglio"
RELEASES="${FOGLIO_RELEASES_URL:-$REPO/releases}"
PUBLIC_KEY="RWTT27n1HSzADR0Sylcq5vOHoO1xUcbnU+VDibwyJpwXsMGmeFAGaWPL"

say() { printf '%s\n' "$*"; }
fail() { printf 'foglio install: %s\n' "$*" >&2; exit 1; }

sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | cut -d ' ' -f 1
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | cut -d ' ' -f 1
  else
    fail "need sha256sum or shasum to verify the download"
  fi
}

main() {
  command -v curl >/dev/null 2>&1 || fail "curl is required"
  command -v tar >/dev/null 2>&1 || fail "tar is required"

  case "$(uname -s)-$(uname -m)" in
    Linux-x86_64) platform=linux-x86_64 ;;
    Darwin-arm64) platform=darwin-aarch64 ;;
    Darwin-x86_64) platform=darwin-x86_64 ;;
    *) fail "no prebuilt notes CLI for $(uname -s) $(uname -m); build from source: $REPO" ;;
  esac

  version="${FOGLIO_VERSION:-}"
  if [ -z "$version" ]; then
    # The /releases/latest redirect names the tag without the rate-limited API.
    latest=$(curl -fsSLI -o /dev/null -w '%{url_effective}' "$RELEASES/latest") ||
      fail "could not reach $RELEASES/latest"
    version="${latest##*/tag/v}"
  fi
  version="${version#v}"
  case "$version" in
    *[!0-9.]* | '' | .* | *. | *..*) fail "not a release version: $version" ;;
  esac

  home="${FOGLIO_HOME:-$HOME/.local/opt/foglio}"
  bin_dir="${FOGLIO_BIN_DIR:-$HOME/.local/bin}"
  asset="foglio-notes-v$version-$platform.tar.gz"
  base="$RELEASES/download/v$version"

  mkdir -p "$home" "$bin_dir"
  # Staged inside $home so the final renames stay on one filesystem.
  stage=$(mktemp -d "$home/.install-XXXXXX")
  trap 'rm -rf "$stage"' EXIT INT TERM

  say "Downloading notes $version ($platform)..."
  curl -fsSL -o "$stage/$asset" "$base/$asset" || fail "could not download $base/$asset"
  curl -fsSL -o "$stage/SHA256SUMS" "$base/SHA256SUMS" || fail "could not download SHA256SUMS"

  if command -v minisign >/dev/null 2>&1; then
    curl -fsSL -o "$stage/SHA256SUMS.minisig" "$base/SHA256SUMS.minisig" ||
      fail "could not download SHA256SUMS.minisig"
    minisign -Vqm "$stage/SHA256SUMS" -P "$PUBLIC_KEY" ||
      fail "SHA256SUMS does not carry a valid release signature; nothing was installed"
    say "Verified the release signature."
  else
    say "minisign not found: checking the checksum only (install minisign to verify the release signature)."
  fi

  expected=$(awk -v name="$asset" '$2 == name || $2 == "*" name { print $1 }' "$stage/SHA256SUMS")
  [ -n "$expected" ] || fail "SHA256SUMS does not list $asset"
  [ "$(sha256 "$stage/$asset")" = "$expected" ] ||
    fail "$asset does not match its checksum; nothing was installed"

  mkdir "$stage/$version"
  tar -xzf "$stage/$asset" -C "$stage/$version" notes README.md LICENSE ||
    fail "could not extract $asset"
  reported=$("$stage/$version/notes" --version) || fail "the downloaded notes does not run"
  [ "$reported" = "notes $version" ] ||
    fail "the downloaded binary reports '$reported', expected 'notes $version'"

  # Put the version in place: a reinstall of the same version steps the old
  # copy aside, and puts it back if the new one cannot take its place.
  previous=$(readlink "$home/current" 2>/dev/null || true)
  if [ -e "$home/$version" ]; then
    mv "$home/$version" "$stage/replaced"
  fi
  if ! mv "$stage/$version" "$home/$version"; then
    [ -e "$stage/replaced" ] && mv "$stage/replaced" "$home/$version"
    fail "could not install into $home/$version"
  fi

  # Repoint `current` by renaming a new link over it, so it always resolves.
  # GNU mv needs -T not to move the link into the directory `current` names;
  # BSD mv has no -T, and there ln -sfh replaces the link instead.
  ln -s "$version" "$stage/current"
  if ! mv -fT "$stage/current" "$home/current" 2>/dev/null; then
    ln -sfh "$version" "$home/current"
  fi

  link="$bin_dir/notes"
  if [ -e "$link" ] && [ ! -L "$link" ]; then
    say "Replacing the standalone $link with a link to the installed release."
  fi
  ln -s "$home/current/notes" "$stage/notes-link"
  mv -f "$stage/notes-link" "$link"

  # Keep the active and the previous release; remove older ones. A reinstall
  # of the active version changes nothing to prune.
  [ "$previous" = "$version" ] || for dir in "$home"/*; do
    name="${dir##*/}"
    case "$name" in current | "$version" | "$previous") continue ;; esac
    case "$name" in *[!0-9.]*) continue ;; esac
    [ -d "$dir" ] && rm -rf "$dir"
  done

  installed=$("$link" --version) || fail "$link does not run after installing"
  say "Installed $installed at $home/$version"
  say "Linked $link -> $home/current/notes"
  case ":$PATH:" in
    *":$bin_dir:"*) ;;
    *) say "Add $bin_dir to your PATH to run notes, e.g. in your shell profile:"
       say "  export PATH=\"$bin_dir:\$PATH\"" ;;
  esac
  say "Update later with: notes update"
}

# Everything runs from here, so a truncated download cannot run half a script.
main "$@"
