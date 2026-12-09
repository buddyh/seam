#!/bin/bash
# Download a tagged Linux x86_64 release of seam, verify its SHA-256 checksum
# against SHA256SUMS, and run contrib/install-linux.sh --skip-build.
#
#   curl -fsSL https://raw.githubusercontent.com/buddyh/seam/main/contrib/install-release.sh | bash
#   curl -fsSL https://raw.githubusercontent.com/buddyh/seam/main/contrib/install-release.sh | bash -s -- --dry-run
#   SEAM_VERSION=v0.1.0 ./contrib/install-release.sh
#
# Options:
#   --version TAG   Install a specific release tag (default: latest release)
#   --dry-run       Pass --dry-run through to contrib/install-linux.sh
#   -h, --help      Show this help text
#
# Environment:
#   SEAM_REPO       GitHub owner/repo (default: buddyh/seam)
#   SEAM_VERSION    Release tag to install (overrides latest lookup)
#   SEAM_BASE_URL   Override download base URL (for offline/local testing)
#   All contrib/install-linux.sh variables (PREFIX, SEAM_CONFIG_DIR,
#   UNIT_NAME, HYPR_CONFIG_DIR, etc.) are forwarded unchanged.
set -euo pipefail

REPO="${SEAM_REPO:-buddyh/seam}"
VERSION="${SEAM_VERSION:-}"
DRY_RUN=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --version)
      [[ $# -ge 2 ]] || { echo "error: --version requires a tag (for example v0.1.0)" >&2; exit 2; }
      VERSION="$2"
      shift 2
      ;;
    --dry-run)
      DRY_RUN=1
      shift
      ;;
    -h|--help)
      if [[ -f "$0" ]]; then
        sed -n '2,19p' "$0" | sed 's/^# \{0,1\}//'
      else
        echo "usage: install-release.sh [--version vX.Y.Z] [--dry-run]"
        echo "See https://github.com/buddyh/seam/blob/main/contrib/install-release.sh"
      fi
      exit 0
      ;;
    *)
      echo "error: unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

os="$(uname -s)"
arch="$(uname -m)"
if [[ "$os" != "Linux" ]]; then
  echo "error: this installer is for Linux (detected $os). On macOS, use Homebrew or Seam.app." >&2
  exit 1
fi
if [[ "$arch" != "x86_64" ]]; then
  echo "error: prebuilt Linux binaries are x86_64 only (detected $arch)." >&2
  echo "Build from source instead: git clone https://github.com/$REPO && cd seam && contrib/install-linux.sh" >&2
  echo "Or install the binary with Cargo: cargo install --git https://github.com/$REPO --locked" >&2
  exit 1
fi

need() {
  command -v "$1" >/dev/null 2>&1 || { echo "error: $1 is required" >&2; exit 1; }
}
need curl
need tar

sha256_file() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    echo "error: sha256sum or shasum is required to verify the download" >&2
    exit 1
  fi
}

if [[ -z "$VERSION" ]]; then
  api_url="https://api.github.com/repos/$REPO/releases/latest"
  VERSION="$(curl -fsSL "$api_url" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -1)"
  if [[ -z "$VERSION" ]]; then
    echo "error: could not determine latest release tag from $api_url (pass --version vX.Y.Z)" >&2
    exit 1
  fi
fi

if [[ "$VERSION" != v* ]]; then
  VERSION="v$VERSION"
fi

ARCHIVE="seam-${VERSION}-x86_64-linux.tar.gz"
BASE_URL="${SEAM_BASE_URL:-https://github.com/$REPO/releases/download/$VERSION}"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

echo "==> downloading $ARCHIVE ($VERSION)"
curl -fsSL "$BASE_URL/$ARCHIVE" -o "$WORK/$ARCHIVE"
curl -fsSL "$BASE_URL/SHA256SUMS" -o "$WORK/SHA256SUMS"

expected="$(awk -v f="$ARCHIVE" '$2 == f || $2 == ("*" f) { print $1; exit }' "$WORK/SHA256SUMS")"
if [[ -z "$expected" ]]; then
  echo "error: $ARCHIVE not found in SHA256SUMS" >&2
  exit 1
fi
actual="$(sha256_file "$WORK/$ARCHIVE")"
if [[ "$actual" != "$expected" ]]; then
  echo "error: SHA-256 mismatch for $ARCHIVE" >&2
  echo "  expected: $expected" >&2
  echo "  actual:   $actual" >&2
  exit 1
fi
echo "==> verified SHA-256 ($actual)"

tar -xzf "$WORK/$ARCHIVE" -C "$WORK"
DIR="$WORK/seam-${VERSION}-x86_64-linux"
if [[ ! -x "$DIR/contrib/install-linux.sh" ]]; then
  echo "error: unexpected archive layout (missing contrib/install-linux.sh)" >&2
  exit 1
fi

install_args=(--skip-build)
if [[ "$DRY_RUN" == 1 ]]; then
  install_args+=(--dry-run)
fi

# The archive ships its binary at target/release/seam; ignore a caller's
# CARGO_TARGET_DIR so install-linux.sh --skip-build finds it.
CARGO_TARGET_DIR= "$DIR/contrib/install-linux.sh" "${install_args[@]}"
