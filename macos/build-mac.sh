#!/bin/zsh
# Builds a universal (Apple Silicon + Intel) "SD Card Utility.app", ad-hoc signed,
# packed as a drag-to-Applications .dmg in dist/macos/ (dist/ is not committed;
# the .dmg is attached to the GitHub release).
# Needs Rust with both targets: rustup target add aarch64-apple-darwin x86_64-apple-darwin
set -euo pipefail
HERE="${0:A:h}"
ROOT="${HERE:h}"
cd "$ROOT"
VERSION=$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)
NAME="SD Card Utility"

# Keep local folder names (user name, home path) out of the binary.
CARGO_DIR="${CARGO_HOME:-$HOME/.cargo}"
# rustc uses the LAST matching prefix, so the most specific comes last.
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$HOME=/home --remap-path-prefix=$CARGO_DIR=/cargo --remap-path-prefix=$ROOT=/src"

cargo test --release --features dev-unelevated --quiet
for t in aarch64-apple-darwin x86_64-apple-darwin; do
  MACOSX_DEPLOYMENT_TARGET=11.0 cargo build --release --target $t
done

OUT="$ROOT/dist/macos"
APP="$OUT/$NAME.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
lipo -create -output "$APP/Contents/MacOS/SDCardUtility" \
  target/aarch64-apple-darwin/release/SDCardUtility target/x86_64-apple-darwin/release/SDCardUtility
cp macos/AppIcon.icns "$APP/Contents/Resources/AppIcon.icns"
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleName</key><string>$NAME</string>
  <key>CFBundleDisplayName</key><string>$NAME</string>
  <key>CFBundleIdentifier</key><string>io.github.criterball.sdcardutility</string>
  <key>CFBundleExecutable</key><string>SDCardUtility</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>CFBundleVersion</key><string>$VERSION</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>LSApplicationCategoryType</key><string>public.app-category.utilities</string>
  <key>NSRemovableVolumesUsageDescription</key><string>Backups, recovered photos and undo files can be saved to removable drives.</string>
  <key>NSDocumentsFolderUsageDescription</key><string>Backups are saved to your Documents folder by default.</string>
  <key>NSDesktopFolderUsageDescription</key><string>Backups and images can be saved to or opened from the Desktop.</string>
  <key>NSDownloadsFolderUsageDescription</key><string>Images such as Raspberry Pi OS downloads can be restored from Downloads.</string>
  <key>NSHumanReadableCopyright</key><string>GNU GPL v3 or later. Use at your own risk.</string>
</dict></plist>
PLIST
codesign --force --deep --sign - "$APP"
codesign --verify --strict "$APP"

DMG="$OUT/SDCardUtility-v$VERSION-macos-universal.dmg"
rm -f "$DMG"
STAGE=$(mktemp -d)
ditto --norsrc --noextattr "$APP" "$STAGE/$NAME.app"
ln -s /Applications "$STAGE/Applications"
hdiutil create -quiet -volname "$NAME $VERSION" -srcfolder "$STAGE" \
  -fs HFS+ -format UDZO -imagekey zlib-level=9 -ov "$DMG"
rm -rf "$STAGE"
hdiutil verify -quiet "$DMG"

lipo -info "$APP/Contents/MacOS/SDCardUtility"
if strings -a "$APP/Contents/MacOS/SDCardUtility" | grep -qE "/Users/|/home/"; then
  echo "ERROR: a local home-folder path is embedded in the binary" >&2; exit 1
fi
shasum -a 256 "$DMG"
ls -la "$DMG"
