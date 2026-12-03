#!/bin/sh
# Install the Foglio `notes` CLI for the current user, without root:
#
#   curl -fsSL https://github.com/acramatte/foglio/releases/latest/download/install.sh | sh
#
# Environment: FOGLIO_VERSION (e.g. 0.6.1; default: latest release),
# FOGLIO_HOME (default ~/.local/opt/foglio), FOGLIO_BIN_DIR (default ~/.local/bin),
# FOGLIO_RELEASES_URL (default: GitHub releases URL).
set -eu

REPO="https://github.com/acramatte/foglio"
RELEASES="${FOGLIO_RELEASES_URL:-$REPO/releases}"
PUBLIC_KEY="RWTT27n1HSzADR0Sylcq5vOHoO1xUcbnU+VDibwyJpwXsMGmeFAGaWPL"

say() { printf '%s\n' "$*"; }
fail() { printf 'foglio install: %s\n' "$*" >&2; exit 1; }

is_xyz_version() {
  case "$1" in
    '' | *[!0-9.]* | .* | *. | *..*) return 1 ;;
  esac
  rest="${1#*.}"
  [ "$rest" != "$1" ] || return 1
  patch="${rest#*.}"
  [ "$patch" != "$rest" ] || return 1
  case "$patch" in
    *.*) return 1 ;;
  esac
}

sha256() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | cut -d ' ' -f 1
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | cut -d ' ' -f 1
  else
    fail "need sha256sum or shasum to verify the download"
  fi
}

replace_link() {
  [ ! -d "$2" ] || [ -L "$2" ] || return 1
  case "$link_mv_flag" in
    -T) mv -fT "$1" "$2" ;;
    -h) mv -fh "$1" "$2" ;;
    *) return 1 ;;
  esac
}

main() {
  command -v curl >/dev/null 2>&1 || fail "curl is required"
  command -v tar >/dev/null 2>&1 || fail "tar is required"

  case "$(uname -s)-$(uname -m)" in
    Linux-x86_64) platform=linux-x86_64 link_mv_flag=-T ;;
    Darwin-arm64) platform=darwin-aarch64 link_mv_flag=-h ;;
    Darwin-x86_64) platform=darwin-x86_64 link_mv_flag=-h ;;
    *) fail "no prebuilt notes CLI for $(uname -s) $(uname -m); build from source: $REPO" ;;
  esac

  version="${FOGLIO_VERSION:-}"
  if [ -z "$version" ]; then
    # The /releases/latest redirect names the tag without the rate-limited API.
    latest=$(curl -fsSLI -o /dev/null -w '%{url_effective}' "$RELEASES/latest") ||
      fail "could not reach $RELEASES/latest"
    case "$latest" in
      */tag/v*) version="${latest##*/tag/v}" ;;
      *) fail "could not resolve a vX.Y.Z tag from $RELEASES/latest" ;;
    esac
  fi
  version="${version#v}"
  is_xyz_version "$version" || fail "not a release version: $version"

  home="${FOGLIO_HOME:-$HOME/.local/opt/foglio}"
  bin_dir="${FOGLIO_BIN_DIR:-$HOME/.local/bin}"
  asset="foglio-notes-v$version-$platform.tar.gz"
  base="$RELEASES/download/v$version"

  mkdir -p "$home" "$bin_dir"
  home=$(cd "$home" && pwd -P)
  bin_dir=$(cd "$bin_dir" && pwd -P)
  stage=$(mktemp -d "$home/.install-XXXXXX")
  bin_link="$bin_dir/.notes-link-$$"
  trap 'rm -rf "$stage" "$bin_link"' EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM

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

  expected=$(awk -v name="$asset" '
    NF == 2 && ($2 == name || $2 == "*" name) {
      d = tolower($1)
      if (length(d) != 64 || d ~ /[^0-9a-f]/) { bad = 1; exit }
      if (found != "" && found != d) { bad = 1; exit }
      found = d
    }
    END { if (!bad && found != "") print found }
  ' "$stage/SHA256SUMS")
  [ -n "$expected" ] || fail "SHA256SUMS does not list $asset"
  [ "$(sha256 "$stage/$asset")" = "$expected" ] ||
    fail "$asset does not match its checksum; nothing was installed"

  mkdir "$stage/$version"
  # -o: owned by whoever runs this, never the archive's build user.
  tar -xozf "$stage/$asset" -C "$stage/$version" notes README.md LICENSE ||
    fail "could not extract $asset"
  reported=$("$stage/$version/notes" --version) || fail "the downloaded notes does not run"
  [ "$reported" = "notes $version" ] ||
    fail "the downloaded binary reports '$reported', expected 'notes $version'"

  previous=$(if cd "$home/current" 2>/dev/null; then pwd -P; fi)
  case "$previous" in
    "$home"/*/*) previous= ;;
    "$home"/*) previous="${previous#"$home"/}" ;;
    *) previous= ;;
  esac
  if [ -e "$home/$version" ] || [ -L "$home/$version" ]; then
    mv "$home/$version" "$stage/replaced"
  fi
  if ! mv "$stage/$version" "$home/$version"; then
    if [ -e "$stage/replaced" ] || [ -L "$stage/replaced" ]; then
      mv "$stage/replaced" "$home/$version"
    fi
    fail "could not install into $home/$version"
  fi

  ln -s "$version" "$stage/current"
  if ! replace_link "$stage/current" "$home/current"; then
    rm -rf "${home:?}/${version:?}"
    if [ -e "$stage/replaced" ] || [ -L "$stage/replaced" ]; then
      mv "$stage/replaced" "$home/$version"
    fi
    fail "could not point $home/current at $version; the active release is unchanged"
  fi

  link="$bin_dir/notes"
  if [ -e "$link" ] && [ ! -L "$link" ]; then
    say "Replacing the standalone $link with a link to the installed release."
  fi
  ln -s "$home/current/notes" "$bin_link"
  replace_link "$bin_link" "$link" || fail "could not link $link"

  [ "$previous" = "$version" ] || for dir in "$home"/*; do
    name="${dir##*/}"
    case "$name" in current | "$version" | "$previous") continue ;; esac
    is_xyz_version "$name" || continue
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
