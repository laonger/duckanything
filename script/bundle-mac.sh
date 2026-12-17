#!/bin/sh
# Bundle the GUI as a macOS .app via cargo-packager, then fix up the
# ad-hoc signature.
#
# Why the fix-up: cargo-packager signs the bundle ad-hoc, but its signature
# expects a Resources dir; without one, `codesign --verify --strict` fails
# with "code has no resources but signature indicates they must be present".
# We create the (empty) Resources dir and re-sign.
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
mkdir -p "$APP/Contents/Resources"
codesign --force --deep -s - "$APP"
codesign --verify --deep --strict "$APP"

echo "OK: $APP"
