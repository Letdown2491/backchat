#!/usr/bin/env bash
# Build the x86_64 AppImage from an already-built release binary. Runs
# INSIDE an ubuntu:24.04 container as root, never on the host: the
# bundled libraries must come from the distro the binary was built on.
#
#   podman run --rm -v "$PWD:/srv:Z" -w /srv ubuntu:24.04 \
#     bash self/packaging/build-appimage.sh <version> [binary]
#
# The binary defaults to target/release/backchat; the result lands in
# self/packaging/appimage/out/. Ported from satori-desktop.
#
# - Linked libraries are bundled and found through a relative RUNPATH.
# - glibc, the graphics stack (Vulkan, Wayland, X11/xcb) and fonts stay
#   the host's (HOST_LIBS), after the AppImage project's excludelist.
#   The floor is the binary's: glibc 2.39.
# - BlueZ is the host's system service, reached over D-Bus as usual.
set -euo pipefail

VERSION="${1:?usage: build-appimage.sh <version> [binary]}"
BINARY="${2:-target/release/backchat}"
ID=io.github.Letdown2491.backchat
PKG=self/packaging
ARCH=$(uname -m)
[[ $ARCH == x86_64 ]] || { echo "only x86_64 is supported, not $ARCH" >&2; exit 1; }
[[ -f $BINARY ]] || { echo "missing $BINARY; build it first" >&2; exit 1; }

# Both pinned by tag and digest. The runtime is passed explicitly,
# because appimagetool otherwise downloads whatever is newest.
TOOL_URL=https://github.com/AppImage/appimagetool/releases/download/1.9.1/appimagetool-x86_64.AppImage
TOOL_SHA=ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0
RUNTIME_URL=https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-x86_64
RUNTIME_SHA=2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d

export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq --no-install-recommends ca-certificates curl file \
    patchelf libdbus-1-3 libxkbcommon0 libxkbcommon-x11-0 libxcb1 >/dev/null

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
APPDIR=$WORK/AppDir
LIB=$APPDIR/usr/lib
mkdir -p "$APPDIR/usr/bin" "$LIB"
install -m 0755 "$BINARY" "$APPDIR/usr/bin/backchat"

HOST_LIBS='^(ld-linux.*|lib(c|m|dl|rt|pthread|resolv|util|mvec|anl|stdc\+\+|gcc_s|GL|EGL|GLX|GLdispatch|OpenGL|GLESv2|drm|gbm|glapi|vulkan|xcb|xcb-dri2|xcb-dri3|X11|X11-xcb|wayland-client|asound|fontconfig|freetype|harfbuzz|fribidi|expat|z|uuid|ICE|SM))\.so(\..*)?$'

# ldd resolves the whole closure in one pass. Assign its output first: a
# failure inside a pipeline would go unnoticed.
deps=$(ldd "$APPDIR/usr/bin/backchat")
if grep 'not found' <<<"$deps"; then
    echo "unresolved libraries" >&2
    exit 1
fi
SRC=$WORK/sources.list
: > "$SRC"
awk '$2 == "=>" { print $3 }' <<<"$deps" | sort -u > "$WORK/deps"
while read -r so; do
    name=${so##*/}
    if [[ $name =~ $HOST_LIBS ]]; then continue; fi
    [[ -e $LIB/$name ]] && continue
    install -m 0644 "$(readlink -f "$so")" "$LIB/$name"
    echo "$so" >> "$SRC"
done < "$WORK/deps"

# RUNPATH is not transitive, so every file carries its own.
for f in "$LIB"/*.so*; do patchelf --set-rpath '$ORIGIN' "$f"; done
patchelf --set-rpath '$ORIGIN/../lib' "$APPDIR/usr/bin/backchat"

# Licenses: Backchat's, plus each bundled package's copyright file.
DOC=$APPDIR/usr/share/doc
mkdir -p "$DOC/backchat"
install -m 0644 LICENSE "$DOC/backchat/LICENSE"
while read -r f; do
    real=$(readlink -f "$f")
    owner=$(dpkg -S "$real" 2>/dev/null || dpkg -S "${real#/usr}" 2>/dev/null) ||
        { echo "no package owns $f" >&2; exit 1; }
    echo "${owner%%:*}"
done < "$SRC" | sort -u > "$WORK/packages"
{
    echo "This AppImage bundles unmodified libraries from these Ubuntu 24.04"
    echo "packages; only the library search path (RUNPATH) was changed. Each"
    echo "package's license is in the directory of the same name."
    echo
    echo "package source version"
    while read -r p; do
        dpkg-query -W -f='${Package} ${source:Package} ${source:Version}\n' "$p" | sort -u
        mkdir -p "$DOC/$p"
        cp -L "/usr/share/doc/$p/copyright" "$DOC/$p/copyright"
    done < "$WORK/packages"
} > "$DOC/backchat/BUNDLED-PACKAGES.txt"

install -Dm 0644 "$PKG/$ID.desktop" "$APPDIR/usr/share/applications/$ID.desktop"
install -Dm 0644 "$PKG/$ID.metainfo.xml" "$APPDIR/usr/share/metainfo/$ID.metainfo.xml"
install -Dm 0644 "$PKG/$ID.png" "$APPDIR/usr/share/icons/hicolor/512x512/apps/$ID.png"
ln -s "usr/share/applications/$ID.desktop" "$APPDIR/$ID.desktop"
ln -s "usr/share/icons/hicolor/512x512/apps/$ID.png" "$APPDIR/$ID.png"
ln -s "$ID.png" "$APPDIR/.DirIcon"

cat > "$APPDIR/AppRun" <<'RUN'
#!/bin/sh
HERE=$(dirname "$(readlink -f "$0")")
exec "$HERE/usr/bin/backchat" "$@"
RUN
chmod 0755 "$APPDIR/AppRun"

curl -fsSL -o "$WORK/appimagetool" "$TOOL_URL"
curl -fsSL -o "$WORK/runtime" "$RUNTIME_URL"
printf '%s  %s\n' "$TOOL_SHA" "$WORK/appimagetool" "$RUNTIME_SHA" "$WORK/runtime" | sha256sum -c
chmod +x "$WORK/appimagetool"

OUT=$PKG/appimage/out
mkdir -p "$OUT"
# No FUSE in the container, so the tool unpacks itself to run.
(cd "$WORK" && ARCH=$ARCH VERSION=$VERSION APPIMAGE_EXTRACT_AND_RUN=1 \
    ./appimagetool --no-appstream --runtime-file "$WORK/runtime" "$APPDIR" "$WORK/out.AppImage")
install -m 0755 "$WORK/out.AppImage" "$OUT/backchat-$VERSION-linux-$ARCH.AppImage"
ls -l "$OUT"
