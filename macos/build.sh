#!/bin/bash
# Build, bundle and sign Seam.app into macos/build/.
#
#   macos/build.sh                  release build, signed with the first
#                                   "Developer ID Application" identity in the
#                                   keychain, or ad hoc when there is none
#   SIGN_IDENTITY="Developer ID Application: Name (TEAMID)" macos/build.sh
#                                   sign with that identity
#   SIGN_IDENTITY=- macos/build.sh  ad-hoc signature (no certificate needed)
#   SKIP_CARGO=1 macos/build.sh     reuse an existing target/release/seam
#
# The result is build/Seam.app. Nothing is installed or launched.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$HERE/.." && pwd)"
BUILD="$HERE/build"
APP="$BUILD/Seam.app"
IDENTITY="${SIGN_IDENTITY:-}"
if [[ -z "$IDENTITY" ]]; then
  IDENTITY="$(security find-identity -v -p codesigning 2>/dev/null |
    sed -n 's/^ *[0-9]*) [0-9A-F]* "\(Developer ID Application: .*\)"$/\1/p' | head -1 || true)"
  if [[ -z "$IDENTITY" ]]; then
    echo "no Developer ID Application identity in the keychain; signing ad hoc" >&2
    IDENTITY="-"
  fi
fi
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -1 || true)"

[[ -n "$VERSION" ]] || { echo "could not read the version from Cargo.toml" >&2; exit 1; }
ICONSET="$BUILD/Seam.iconset"
trap 'rm -rf "$ICONSET"' EXIT

if [[ -z "${SKIP_CARGO:-}" ]]; then
  echo "==> cargo build --release --locked"
  (cd "$ROOT" && cargo build --release --locked)
fi
DAEMON="$ROOT/target/release/seam"
[[ -x "$DAEMON" ]] || { echo "missing $DAEMON" >&2; exit 1; }

echo "==> swift build -c release"
(cd "$HERE" && swift build -c release --product Seam)
APP_BIN="$(cd "$HERE" && swift build -c release --product Seam --show-bin-path)/Seam"

echo "==> assemble $APP"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Helpers" "$APP/Contents/Resources"
cp "$APP_BIN" "$APP/Contents/MacOS/Seam"
cp "$DAEMON" "$APP/Contents/Helpers/seam"
sed "s/@VERSION@/$VERSION/g" "$HERE/Resources/Info.plist" > "$APP/Contents/Info.plist"

rm -rf "$ICONSET"
swift "$HERE/make-icon.swift" "$ICONSET"
iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/Seam.icns"

echo "==> codesign ($IDENTITY)"
SIGN=(codesign --force --options runtime --timestamp --sign "$IDENTITY")
[[ "$IDENTITY" == "-" ]] && SIGN=(codesign --force --options runtime --sign -)
# Inside out: helper first, then the app that contains it.
"${SIGN[@]}" --identifier dev.seam.seam --entitlements "$HERE/Resources/Seam.entitlements" "$APP/Contents/Helpers/seam"
"${SIGN[@]}" --identifier dev.seam.Seam --entitlements "$HERE/Resources/Seam.entitlements" "$APP"

echo "==> verify"
codesign --verify --deep --strict --verbose=2 "$APP"
if [[ "$IDENTITY" != "-" ]]; then
  spctl -a -vv "$APP" || echo "spctl rejected the app (expected until it is notarized)"
fi
echo "built $APP"
