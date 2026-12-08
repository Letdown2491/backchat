#!/bin/sh
# Build the Alpine apk (musl, x86_64). Runs INSIDE an alpine:3.22
# container as root, never on the host:
#
#   podman run --rm -v "$PWD:/srv:Z" -w /srv alpine:3.22 sh self/packaging/build-apk.sh <version>
#
# release.yml's apk job runs the same command. Ported from satori-desktop.
#
# APK_SIGN_PRIVATE_KEY (the CI secret) signs every release with one key,
# so users trust the shipped .pub once. Unset (local builds), a throwaway
# key signs instead.
set -eu

VERSION="${1:?usage: build-apk.sh <version> (e.g. 0.3.1)}"
WORK=/home/builder/pkg/backchat
OUT=/srv/self/packaging/apk/out

apk add -q abuild build-base sudo curl tar git openssl pkgconfig \
	fontconfig-dev freetype-dev libxkbcommon-dev wayland-dev \
	vulkan-headers vulkan-loader-dev libxcb-dev dbus-dev clang bash python3

# abuild refuses root: a builder user owns the build, with passwordless
# sudo for abuild -r's dependency installs (a build container, not a
# security boundary).
adduser -D builder 2>/dev/null || true
addgroup builder abuild 2>/dev/null || true
echo 'builder ALL=(ALL) NOPASSWD: ALL' > /etc/sudoers.d/builder
chmod 0440 /etc/sudoers.d/builder
mkdir -p /var/cache/distfiles
chown root:abuild /var/cache/distfiles
chmod g+w /var/cache/distfiles
mkdir -p "$WORK" "$OUT"

# The source: the tracked files of this checkout (no target/, no vendor/),
# so a local build can package work that is not tagged yet.
git config --global --add safe.directory /srv
git -C /srv ls-files -z | tar -C /srv --null -T - \
	--transform "s,^,backchat-$VERSION/," -czf "$WORK/backchat-$VERSION.tar.gz"
cp /srv/self/packaging/apk/APKBUILD "$WORK/APKBUILD"
sed -i "s/^pkgver=.*/pkgver=$VERSION/" "$WORK/APKBUILD"
chown -R builder:builder /home/builder

# Alpine's system cargo can lag the lockfile; use rustup's stable.
su builder -c "curl -fsSL https://sh.rustup.rs | sh -s -- -y --default-toolchain stable --profile minimal"

KEYNAME="backchat@letdown2491"
if [ -n "${APK_SIGN_PRIVATE_KEY:-}" ]; then
	umask 077
	install -d -o builder -g builder -m 0700 /home/builder/.abuild
	printf '%s\n' "$APK_SIGN_PRIVATE_KEY" > "/home/builder/.abuild/$KEYNAME.rsa"
	# The public half is derived from the private one, so they cannot drift.
	openssl rsa -in "/home/builder/.abuild/$KEYNAME.rsa" -pubout \
		> "/home/builder/.abuild/$KEYNAME.rsa.pub" 2>/dev/null
	umask 022
	echo "PACKAGER_PRIVKEY=\"/home/builder/.abuild/$KEYNAME.rsa\"" >> /home/builder/.abuild/abuild.conf
else
	su builder -c "abuild-keygen -a -n"
fi
chown -R builder:builder /home/builder/.abuild
cp /home/builder/.abuild/*.pub /etc/apk/keys/
# apk index runs as the builder and must read the key: Alpine's own are 0644.
chmod 0644 /etc/apk/keys/*.pub
su builder -c "test -r /etc/apk/keys/$(basename /home/builder/.abuild/*.pub)"

su builder -c "cd $WORK && abuild checksum && abuild -r"

# apk file names carry no arch; name them like the other release files.
ARCH=$(apk --print-arch)
find /home/builder/packages -name '*.apk' | while read -r f; do
	cp "$f" "$OUT/$(basename "$f" .apk)-$ARCH.apk"
done
# The public key keeps its own name: apk finds a key in /etc/apk/keys by
# the name the signature records, so a renamed copy reads as untrusted.
# With the CI secret that name is backchat@letdown2491.rsa.pub, the same
# for every release.
cp /home/builder/.abuild/*.pub "$OUT/"
ls -la "$OUT"
