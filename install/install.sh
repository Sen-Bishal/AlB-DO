#!/bin/sh
# Install albedo on Linux or macOS.
#
#   curl -fsSL https://github.com/Sen-Bishal/AlB-DO/releases/latest/download/install.sh | sh
#   curl -fsSL .../install.sh | ALBEDO_VERSION=v1.1.0-rc.1 sh     # a pre-release
#
# Downloads the archive for this machine from the release, checks it against
# the release's SHA256SUMS, refuses on any mismatch, and puts `albedo` in
# ~/.albedo/bin (or $ALBEDO_INSTALL). No sudo, no telemetry, nothing outside
# that folder.
#
# ALBEDO_VERSION   a release tag (default: the latest full release)
# ALBEDO_INSTALL   where the binary goes (default: $HOME/.albedo/bin)
# ALBEDO_BASE_URL  where releases live; for testing against a local server
set -eu

REPO_RELEASES="https://github.com/Sen-Bishal/AlB-DO/releases"
VERSION="${ALBEDO_VERSION:-latest}"
if [ -n "${ALBEDO_BASE_URL:-}" ]; then
  BASE="$ALBEDO_BASE_URL"
elif [ "$VERSION" = latest ]; then
  BASE="$REPO_RELEASES/latest/download"
else
  BASE="$REPO_RELEASES/download/$VERSION"
fi
DEST="${ALBEDO_INSTALL:-$HOME/.albedo/bin}"

say() { printf 'albedo install: %s\n' "$*"; }
die() { printf 'albedo install: error: %s\n' "$*" >&2; exit 1; }

case "$(uname -s)" in
  Linux) os=unknown-linux-gnu ;;
  Darwin) os=apple-darwin ;;
  *) die "unsupported system $(uname -s); see $REPO_RELEASES" ;;
esac
case "$(uname -m)" in
  x86_64 | amd64) arch=x86_64 ;;
  arm64 | aarch64) arch=aarch64 ;;
  *) die "unsupported machine $(uname -m); see $REPO_RELEASES" ;;
esac
TARGET="$arch-$os"

if command -v curl >/dev/null 2>&1; then
  fetch() { curl -fsSL -o "$2" "$1"; }
elif command -v wget >/dev/null 2>&1; then
  fetch() { wget -q -O "$2" "$1"; }
else
  die "needs curl or wget"
fi
if command -v sha256sum >/dev/null 2>&1; then
  digest() { sha256sum "$1" | cut -d' ' -f1; }
elif command -v shasum >/dev/null 2>&1; then
  digest() { shasum -a 256 "$1" | cut -d' ' -f1; }
else
  die "needs sha256sum or shasum to verify the download"
fi

TMP="$(mktemp -d)"
STAGE=""
trap 'rm -rf "$TMP"; [ -z "$STAGE" ] || rm -rf "$STAGE"' EXIT
trap 'exit 1' HUP INT TERM

fetch "$BASE/SHA256SUMS" "$TMP/SHA256SUMS" || die "could not download $BASE/SHA256SUMS"
LINE="$(grep -- "-$TARGET\.tar\.gz\$" "$TMP/SHA256SUMS" || true)"
[ -n "$LINE" ] || die "this release has no build for $TARGET"
[ "$(printf '%s\n' "$LINE" | wc -l)" -eq 1 ] || die "this release has multiple builds for $TARGET"
WANT="$(printf '%s' "$LINE" | cut -d' ' -f1)"
FILE="$(printf '%s' "$LINE" | sed 's/^[0-9a-f]* [ *]*//')"

say "downloading $FILE"
fetch "$BASE/$FILE" "$TMP/$FILE" || die "could not download $BASE/$FILE"
GOT="$(digest "$TMP/$FILE")"
[ "$GOT" = "$WANT" ] || die "checksum mismatch for $FILE (expected $WANT, got $GOT); nothing installed"

tar -xzf "$TMP/$FILE" -C "$TMP"
BIN="$(find "$TMP" -type f -name albedo -perm -u+x | head -n 1)"
[ -n "$BIN" ] || die "the archive holds no albedo binary"
mkdir -p "$DEST"
STAGE="$(mktemp -d "$DEST/.albedo.XXXXXX")"
cp "$BIN" "$STAGE/albedo"
chmod 755 "$STAGE/albedo"
INSTALLED="$("$STAGE/albedo" --version)" || die "the downloaded binary failed its version check; nothing installed"
# Refuse a directory named albedo instead of moving the binary inside it.
mv -f "$STAGE/albedo" "$DEST/"

say "installed $INSTALLED to $DEST/albedo"
case ":$PATH:" in
  *":$DEST:"*) ;;
  *) say "add it to your PATH, e.g. in ~/.profile or ~/.zshrc:"
     printf '    export PATH="%s:$PATH"\n' "$DEST" ;;
esac
