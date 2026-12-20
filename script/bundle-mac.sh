#!/bin/sh
# Bundle the GUI as a macOS .app via cargo-packager, compile the macOS 26
# `.icon` bundle into Assets.car + .icns, then fix up the ad-hoc signature.
#
# Why actool: cargo-packager 0.11 only understands .icns/PNG icons and
# writes CFBundleIconFile. actool compiles the .icon bundle into Assets.car
# (used by macOS 26) and a legacy .icns fallback, and tells us the
# CFBundleIconFile/CFBundleIconName keys to set.
#
# Why the signature fix-up: cargo-packager signs the bundle ad-hoc, but its
# signature expects a Resources dir; without one, `codesign --verify --strict`
# fails with "code has no resources but signature indicates they must be
# present". We create the Resources dir, install the icon files and re-sign.
#
# Usage: script/bundle-mac.sh
# Output: <cargo target-dir>/release/DuckAnything.app
#
# The target dir comes from cargo config ([build] target-dir) and/or
# CARGO_TARGET_DIR, so we ask cargo instead of assuming ./target.
set -eu

cd "$(dirname "$0")/.."

cargo packager --release -p duckanything-gui

TARGET_DIR=$(cargo metadata --format-version 1 --no-deps \
  | grep -o '"target_directory":"[^"]*"' | head -1 | cut -d'"' -f4)
APP="$TARGET_DIR/release/DuckAnything.app"
RESOURCES="$APP/Contents/Resources"
PLIST="$APP/Contents/Info.plist"
mkdir -p "$RESOURCES"

ICON_SRC="assets/duckanything-macosx.icon"
if [ -d "$ICON_SRC" ]; then
  ICON_NAME=$(basename "$ICON_SRC" .icon)
  TMP=$(mktemp -d)
  trap 'rm -rf "$TMP"' EXIT
  xcrun actool \
    --compile "$TMP" \
    --platform macosx \
    --minimum-deployment-target 26.0 \
    --app-icon "$ICON_NAME" \
    --output-partial-info-plist "$TMP/partial.plist" \
    "$ICON_SRC" >/dev/null
  cp "$TMP/Assets.car" "$RESOURCES/"
  cp "$TMP/$ICON_NAME.icns" "$RESOURCES/"
  /usr/libexec/PlistBuddy -c "Delete :CFBundleIconFile" "$PLIST" >/dev/null 2>&1 || true
  /usr/libexec/PlistBuddy -c "Add :CFBundleIconFile string $ICON_NAME" "$PLIST"
  /usr/libexec/PlistBuddy -c "Delete :CFBundleIconName" "$PLIST" >/dev/null 2>&1 || true
  /usr/libexec/PlistBuddy -c "Add :CFBundleIconName string $ICON_NAME" "$PLIST"
  rm -rf "$TMP"
  trap - EXIT
fi

codesign --force --deep -s - "$APP"
codesign --verify --deep --strict "$APP"

echo "OK: $APP"
