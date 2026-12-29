#!/bin/bash
# On Linux: builds SD Card Utility and packs it as .deb and AppImage into OUT_DIR.
#   linux/make_linux.sh OUT_DIR [APPIMAGETOOL]
# Needs Rust, dpkg-dev, desktop-file-utils and appimagetool (https://github.com/AppImage/appimagetool).
set -euo pipefail
out=${1:?output folder}; tool=${2:-appimagetool}
root=$(cd "$(dirname "$0")/.." && pwd); mkdir -p "$out"; out=$(cd "$out" && pwd)
cd "$root"; target=${CARGO_TARGET_DIR:-$PWD/target}; app=sdcardutility
ver=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1 | tr -d '\r')
# No home folder or build paths inside the published program. The last one that fits counts: from general to exact.
export RUSTFLAGS="--remap-path-prefix=$HOME=/home --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo --remap-path-prefix=$root=/src"
cargo build --release --locked
exe=$target/release/SDCardUtility
if grep -aqF -e "$HOME/" -e "$root" "$exe"; then echo "A local path is still inside the program" >&2; exit 1; fi

stage=$(mktemp -d); trap 'rm -rf "$stage"' EXIT
put() {
  install -Dm755 "$exe" "$1/usr/bin/$app"
  install -Dm644 linux/$app.desktop "$1/usr/share/applications/$app.desktop"
  install -Dm644 res/icon128.png "$1/usr/share/icons/hicolor/128x128/apps/$app.png"
}
desktop-file-validate linux/$app.desktop

d=$stage/deb; put "$d"; doc=$d/usr/share/doc/$app; mkdir -p "$doc" "$d/DEBIAN"
cat > "$doc/copyright" <<C
Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/
Upstream-Name: SD Card Utility
Source: https://github.com/criterball/SDCardUtility

Files: *
Copyright: 2026 criterball
License: GPL-3+
 This program is free software: you can redistribute it and/or modify it under
 the terms of the GNU General Public License, version 3 or later. On Debian
 systems the full text is in /usr/share/common-licenses/GPL-3.
Comment: Built with Claude (Anthropic).
C
printf '%s (%s) stable; urgency=medium\n\n  * Changes: https://github.com/criterball/SDCardUtility\n\n -- criterball <81197639+criterball@users.noreply.github.com>  %s\n' "$app" "$ver" "$(date -R)" | gzip -9n > "$doc/changelog.gz"
cp THIRD_PARTY.md "$doc/"; chmod 644 "$doc"/*
mkdir "$stage/debian"; printf 'Source: %s\n\nPackage: %s\nArchitecture: any\n' $app $app > "$stage/debian/control"
needs=$(cd "$stage" && dpkg-shlibdeps -O deb/usr/bin/$app 2>/dev/null | sed -n 's/^shlibs:Depends=//p')
cat > "$d/DEBIAN/control" <<C
Package: $app
Version: $ver
Section: utils
Priority: optional
Architecture: $(dpkg --print-architecture)
Installed-Size: $(du -sk "$d/usr" | cut -f1)
Depends: $needs, libgl1, libegl1, libx11-6, libx11-xcb1, libxcursor1, libxi6, libxkbcommon0, libxkbcommon-x11-0
Recommends: pkexec | policykit-1, xdg-desktop-portal, zenity, libwayland-client0
Maintainer: criterball <81197639+criterball@users.noreply.github.com>
Homepage: https://github.com/criterball/SDCardUtility
Description: backs up, restores, tests and rescues SD cards
 Copies an SD card into a compressed image file and writes it back, also onto a
 smaller or larger card. It understands Raspberry Pi cards.
 .
 It can also check a card for fakes and bad areas, measure its speed, find lost
 partitions, and recover photos and videos.
C
find "$d" -type d -exec chmod 755 {} +
dpkg-deb --root-owner-group --build "$d" "$out/${app}_${ver}_$(dpkg --print-architecture).deb" >/dev/null

a=$stage/SDCardUtility.AppDir; put "$a"
cp linux/$app.desktop "$a/"; cp res/icon128.png "$a/$app.png"; ln -s usr/bin/$app "$a/AppRun"
ARCH=$(uname -m) APPIMAGE_EXTRACT_AND_RUN=1 "$tool" --no-appstream "$a" "$out/SDCardUtility-$ver-$(uname -m).AppImage" >/dev/null 2>&1
echo "needs glibc $(objdump -T "$exe" | grep -o 'GLIBC_[0-9.]*' | sort -Vu | tail -1)"
ls -l "$out"
