#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Usage: packaging/linux/appimage.sh <stage-dir> <out-file>
# Builds an x86_64 AppImage from the staged package directory of package.sh: the binaries go to usr/bin, the mod data
# and the GeoIP database to usr/share/rustora, where the binaries find them as the engine directory. The AppImage
# bundles no libraries, like the archive. appimagetool and the AppImage runtime are pinned releases, downloaded into
# $APPIMAGE_TOOLS (default target/appimage-tools) and checked against their SHA-256 sums. appimagetool runs extracted,
# so it needs no FUSE, but it needs the file command.
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
stage="$(cd "$1" && pwd)"
out="$2"
tool_version=1.9.1
tool_sha256=ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0
runtime_version=20251108
runtime_sha256=2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d
tools="$(mkdir -p "${APPIMAGE_TOOLS:-$root/target/appimage-tools}" && cd "${APPIMAGE_TOOLS:-$root/target/appimage-tools}" && pwd)"

fetch() {
  local file="$1" url="$2" sha256="$3"
  if ! echo "$sha256  $file" | (cd "$tools" && sha256sum -c --status - 2> /dev/null); then
    curl -fsSL -o "$tools/$file" "$url"
    echo "$sha256  $file" | (cd "$tools" && sha256sum -c --quiet -)
  fi
}
fetch "appimagetool-$tool_version-x86_64.AppImage" \
  "https://github.com/AppImage/appimagetool/releases/download/$tool_version/appimagetool-x86_64.AppImage" "$tool_sha256"
fetch "runtime-$runtime_version-x86_64" \
  "https://github.com/AppImage/type2-runtime/releases/download/$runtime_version/runtime-x86_64" "$runtime_sha256"
tool="$tools/appimagetool-$tool_version"
if [ ! -x "$tool/AppRun" ]; then
  rm -rf "$tool" "$tools/squashfs-root"
  chmod 755 "$tools/appimagetool-$tool_version-x86_64.AppImage"
  (cd "$tools" && "./appimagetool-$tool_version-x86_64.AppImage" --appimage-extract > /dev/null)
  mv "$tools/squashfs-root" "$tool"
fi

appdir="$out.AppDir"
rm -rf "$appdir"
mkdir -p "$appdir/usr/bin" "$appdir/usr/share/rustora" "$appdir/usr/share/doc/rustora" \
  "$appdir/usr/share/applications" "$appdir/usr/share/icons/hicolor/256x256/apps"
install -m 755 "$stage/rustora-pc" "$stage/rustora-server" "$appdir/usr/bin/"
cp -R "$stage/mods" "$appdir/usr/share/rustora/"
for geoip in "$stage"/*.ZIP; do
  if [ -f "$geoip" ]; then cp "$geoip" "$appdir/usr/share/rustora/"; fi
done
cp "$stage/COPYING" "$stage/AUTHORS" "$stage/README.md" "$stage/ASSETS.md" "$appdir/usr/share/doc/rustora/"
install -m 755 "$root/packaging/linux/AppRun" "$appdir/"
cp "$root/packaging/linux/rustora.desktop" "$appdir/"
cp "$root/packaging/linux/rustora.desktop" "$appdir/usr/share/applications/"
cp "$root/packaging/linux/rustora.png" "$appdir/"
cp "$root/packaging/linux/rustora.png" "$appdir/usr/share/icons/hicolor/256x256/apps/"
ln -s rustora.png "$appdir/.DirIcon"
rm -f "$out"
ARCH=x86_64 "$tool/AppRun" --no-appstream --runtime-file "$tools/runtime-$runtime_version-x86_64" "$appdir" "$out"
rm -rf "$appdir"
echo "$out"
