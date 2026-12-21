#!/usr/bin/env bash
# Build sweepmac.app (a menu-bar agent bundling all three binaries) and a
# sweepmac.dmg installer. macOS only — uses sips / iconutil / hdiutil.
#
# Signing (all optional; the release workflow sets them from secrets):
#   SIGN_IDENTITY      "Developer ID Application: Name (TEAMID)". Signs the
#                      binaries, app and dmg with the hardened runtime. Unset:
#                      the app is ad-hoc signed, which runs locally but is
#                      blocked by Gatekeeper once downloaded.
#   NOTARY_KEY_PATH    App Store Connect API key (.p8). With NOTARY_KEY_ID and
#   NOTARY_KEY_ID      NOTARY_ISSUER_ID, the signed dmg is notarized and the
#   NOTARY_ISSUER_ID   ticket stapled, so Gatekeeper lets it open.
set -euo pipefail

SIGN_IDENTITY="${SIGN_IDENTITY:-}"
NOTARY_KEY_PATH="${NOTARY_KEY_PATH:-}"

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

APP="dist/sweepmac.app"
ICONSET="dist/sweepmac.iconset"
BASE_PNG="dist/icon-1024.png"

echo "==> building release binaries (gui tray pkg)"
cargo build --release --features "gui tray pkg"

echo "==> assembling $APP"
rm -rf dist
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources" "$ICONSET"
cp target/release/sweepmac target/release/sweepmac-gui target/release/sweepmac-tray \
    "$APP/Contents/MacOS/"
cp packaging/Info.plist "$APP/Contents/Info.plist"
# Stamp the bundle version from Cargo.toml so the plist cannot drift.
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
/usr/libexec/PlistBuddy -c "Set :CFBundleVersion $VERSION" \
    -c "Set :CFBundleShortVersionString $VERSION" "$APP/Contents/Info.plist" >/dev/null

echo "==> generating icon"
target/release/sweepmac-iconfile "$BASE_PNG" 1024
# Standard iconset sizes (1x and 2x).
for s in 16 32 128 256 512; do
    sips -z "$s" "$s" "$BASE_PNG" --out "$ICONSET/icon_${s}x${s}.png" >/dev/null
    d=$((s * 2))
    sips -z "$d" "$d" "$BASE_PNG" --out "$ICONSET/icon_${s}x${s}@2x.png" >/dev/null
done
iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/sweepmac.icns"

echo "==> signing"
if [ -n "$SIGN_IDENTITY" ]; then
    # Nested executables first, then the bundle (whose main executable is
    # sweepmac-tray). --options runtime is required for notarization.
    for bin in sweepmac sweepmac-gui sweepmac-tray; do
        codesign --force --options runtime --timestamp \
            --sign "$SIGN_IDENTITY" "$APP/Contents/MacOS/$bin"
    done
    codesign --force --options runtime --timestamp --sign "$SIGN_IDENTITY" "$APP"
else
    # The linker's per-binary ad-hoc signature leaves the bundle unsealed,
    # which Gatekeeper reports as "code has no resources but signature
    # indicates they must be present". Seal it ad hoc instead.
    echo "    SIGN_IDENTITY not set: ad-hoc signing (not for distribution)"
    codesign --force --deep --sign - "$APP"
fi
codesign --verify --deep --strict "$APP"

echo "==> building dmg"
# Stage the .app next to an Applications shortcut so users can drag-to-install.
STAGE="dist/dmg"
rm -rf "$STAGE"
mkdir -p "$STAGE"
cp -R "$APP" "$STAGE/"
ln -s /Applications "$STAGE/Applications"
hdiutil create -volname sweepmac -srcfolder "$STAGE" -ov -format UDZO dist/sweepmac.dmg >/dev/null
rm -rf "$STAGE"

if [ -n "$SIGN_IDENTITY" ]; then
    codesign --force --timestamp --sign "$SIGN_IDENTITY" dist/sweepmac.dmg
fi

if [ -n "$SIGN_IDENTITY" ] && [ -n "$NOTARY_KEY_PATH" ]; then
    echo "==> notarizing dist/sweepmac.dmg (usually a few minutes)"
    : "${NOTARY_KEY_ID:?NOTARY_KEY_ID must be set with NOTARY_KEY_PATH}"
    : "${NOTARY_ISSUER_ID:?NOTARY_ISSUER_ID must be set with NOTARY_KEY_PATH}"
    RESULT="dist/notary-result.json"
    xcrun notarytool submit dist/sweepmac.dmg \
        --key "$NOTARY_KEY_PATH" --key-id "$NOTARY_KEY_ID" --issuer "$NOTARY_ISSUER_ID" \
        --wait --output-format json > "$RESULT"
    STATUS="$(plutil -extract status raw -o - "$RESULT")"
    if [ "$STATUS" != "Accepted" ]; then
        # The log names each rejected file and why.
        ID="$(plutil -extract id raw -o - "$RESULT")"
        xcrun notarytool log "$ID" \
            --key "$NOTARY_KEY_PATH" --key-id "$NOTARY_KEY_ID" --issuer "$NOTARY_ISSUER_ID" || true
        echo "notarization failed: $STATUS" >&2
        exit 1
    fi
    xcrun stapler staple dist/sweepmac.dmg
    xcrun stapler validate dist/sweepmac.dmg
    rm -f "$RESULT"
elif [ -n "$SIGN_IDENTITY" ]; then
    echo "    NOTARY_KEY_PATH not set: signed but not notarized"
fi

echo "==> done:"
echo "    $APP"
echo "    dist/sweepmac.dmg"
