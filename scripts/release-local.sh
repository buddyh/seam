#!/bin/bash
# Build a Developer ID signed Seam.app on this Mac, optionally notarize it,
# and optionally attach it to the GitHub release for a tag.
#
#   scripts/release-local.sh v0.1.0             build, sign and zip only
#   scripts/release-local.sh v0.1.0 --upload    also upload to the release
#
# Signing secrets are not stored in CI, so release.yml publishes only an
# ad-hoc signed app. This script adds the signed one. It never creates a tag
# or a release: push the tag first and let release.yml make the draft.
#
#   SIGN_IDENTITY   "Developer ID Application: Name (TEAMID)". Default: the
#                   first Developer ID Application identity in the keychain.
#   NOTARY_PROFILE  a notarytool keychain profile (see
#                   `xcrun notarytool store-credentials`). When set, the app
#                   is notarized and the ticket stapled before zipping.
#   SKIP_CARGO=1    reuse an existing target/release/seam
#
# Output: dist/Seam-<tag>-macos-<arch>.zip and dist/SHA256SUMS.local.
# With --upload the zip goes to the release and its checksum is added to the
# release's SHA256SUMS.
set -euo pipefail

TAG="${1:-}"
UPLOAD=0
[[ "${2:-}" == "--upload" ]] && UPLOAD=1
if [[ -z "$TAG" || "$TAG" != v* ]]; then
  echo "usage: scripts/release-local.sh vX.Y.Z [--upload]" >&2
  exit 2
fi

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
if [[ "${TAG#v}" != "$VERSION" ]]; then
  echo "tag $TAG does not match Cargo.toml version $VERSION" >&2
  exit 1
fi
if [[ -n "$(git status --porcelain)" ]]; then
  echo "the working tree has changes; build a release from a clean checkout" >&2
  exit 1
fi
if [[ "$(git rev-parse HEAD)" != "$(git rev-parse "$TAG^{commit}" 2>/dev/null)" ]]; then
  echo "HEAD is not at $TAG; run: git checkout $TAG" >&2
  exit 1
fi

if [[ -z "${SIGN_IDENTITY:-}" ]]; then
  SIGN_IDENTITY="$(security find-identity -v -p codesigning 2>/dev/null |
    sed -n 's/^ *[0-9]*) [0-9A-F]* "\(Developer ID Application: .*\)"$/\1/p' | head -1 || true)"
fi
if [[ -z "$SIGN_IDENTITY" || "$SIGN_IDENTITY" == "-" ]]; then
  echo "no Developer ID Application identity; set SIGN_IDENTITY" >&2
  exit 1
fi
export SIGN_IDENTITY

macos/build.sh

APP="macos/build/Seam.app"
ARCH="$(uname -m)"
mkdir -p dist
ZIP="dist/Seam-$TAG-macos-$ARCH.zip"
rm -f "$ZIP"

if [[ -n "${NOTARY_PROFILE:-}" ]]; then
  echo "==> notarize"
  ditto -c -k --sequesterRsrc --keepParent "$APP" "$ZIP"
  xcrun notarytool submit "$ZIP" --keychain-profile "$NOTARY_PROFILE" --wait
  xcrun stapler staple "$APP"
  rm -f "$ZIP"
  spctl -a -vv "$APP"
else
  echo "NOTARY_PROFILE is not set: the app is signed but not notarized" >&2
fi

ditto -c -k --sequesterRsrc --keepParent "$APP" "$ZIP"
(cd dist && shasum -a 256 "$(basename "$ZIP")" > SHA256SUMS.local)
cat dist/SHA256SUMS.local

if [[ "$UPLOAD" == 1 ]]; then
  echo "==> upload to release $TAG"
  WORK="$(mktemp -d)"
  trap 'rm -rf "$WORK"' EXIT
  gh release download "$TAG" --pattern SHA256SUMS --dir "$WORK"
  NAME="$(basename "$ZIP")"
  { grep -v "  $NAME\$" "$WORK/SHA256SUMS" || true; cat dist/SHA256SUMS.local; } > "$WORK/SHA256SUMS.new"
  mv "$WORK/SHA256SUMS.new" "$WORK/SHA256SUMS"
  gh release upload "$TAG" "$ZIP" "$WORK/SHA256SUMS" --clobber
  echo "uploaded $NAME and the updated SHA256SUMS"
fi
