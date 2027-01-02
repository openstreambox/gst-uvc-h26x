#!/bin/sh
# SPDX-FileCopyrightText: 2026 Paul Golmann and contributors
# SPDX-License-Identifier: LGPL-2.1-or-later
# Build the plugin for one Debian architecture and pack it as
# gstreamer1.0-libuvcsrc_<version>_<arch>.deb. Runs inside the image built
# from packaging/Dockerfile, with the source at /src and output to /out.
set -eu
ARCH=$1
VERSION=$2
case $ARCH in
  amd64) TRIPLET=x86_64-linux-gnu; TARGET=x86_64-unknown-linux-gnu ;;
  arm64) TRIPLET=aarch64-linux-gnu; TARGET=aarch64-unknown-linux-gnu
         export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc
         export PKG_CONFIG_ALLOW_CROSS=1
         export PKG_CONFIG_LIBDIR=/usr/lib/aarch64-linux-gnu/pkgconfig:/usr/share/pkgconfig ;;
  *) echo "unknown arch $ARCH" >&2; exit 2 ;;
esac
cd /src
cargo build --release --locked --target "$TARGET" --lib
SO=$CARGO_TARGET_DIR/$TARGET/release/libgstlibuvch264src.so
ROOT=$(mktemp -d)
chmod 0755 "$ROOT"
DIR=$ROOT/usr/lib/$TRIPLET/gstreamer-1.0
mkdir -p "$DIR" "$ROOT/DEBIAN"
install -m 0644 "$SO" "$DIR/libgstlibuvch264src.so"
case $ARCH in
  arm64) aarch64-linux-gnu-strip --strip-unneeded "$DIR/libgstlibuvch264src.so" ;;
  *) strip --strip-unneeded "$DIR/libgstlibuvch264src.so" ;;
esac
DOC=$ROOT/usr/share/doc/gstreamer1.0-libuvcsrc
mkdir -p "$DOC"
install -m 0644 packaging/copyright "$DOC/copyright"
SIZE=$(du -sk "$ROOT/usr" | cut -f1)
cat > "$ROOT/DEBIAN/control" <<CTL
Package: gstreamer1.0-libuvcsrc
Version: $VERSION
Architecture: $ARCH
Section: video
Priority: optional
Installed-Size: $SIZE
Maintainer: OpenStreamBox <hello@irlcommons.org>
Depends: libgstreamer1.0-0 (>= 1.26), libgstreamer-plugins-base1.0-0 (>= 1.26), libusb-1.0-0 (>= 2:1.0.21), libc6 (>= 2.41)
Provides: gstreamer1.0-libuvch264src (= $VERSION)
Replaces: gstreamer1.0-libuvch264src
Conflicts: gstreamer1.0-libuvch264src
Description: GStreamer source for UVC cameras with H.264 or H.265 output
 Reads H.264 or H.265 from UVC cameras over libusb and provides the
 libuvch264src, libuvch26xsrc and libuvcsrc elements.
CTL
OUT=/out/gstreamer1.0-libuvcsrc_${VERSION}_${ARCH}.deb
dpkg-deb --root-owner-group -Zxz --build "$ROOT" "$OUT"
rm -rf "$ROOT"
echo "built $OUT"
