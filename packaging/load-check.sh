#!/bin/sh
# SPDX-FileCopyrightText: 2026 Paul Golmann and contributors
# SPDX-License-Identifier: LGPL-2.1-or-later
# Installs a built package in a clean Debian trixie container (glibc 2.41,
# GStreamer 1.26) and inspects the plugin with a new registry.
# Usage: load-check.sh ARCH DEB_DIR VERSION
set -eu
ARCH=$1 OUT=$2 VERSION=$3
DEB=gstreamer1.0-libuvcsrc_${VERSION}_${ARCH}.deb
docker run --rm --name "uvcsrc-rs-load-$ARCH-$$" --platform "linux/$ARCH" \
  -v "$OUT:/debs:ro" debian:trixie-slim sh -euc "
    apt-get update -qq
    DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends gstreamer1.0-tools /debs/$DEB >/dev/null
    echo '== installed'; dpkg -s gstreamer1.0-libuvcsrc | grep -E '^(Status|Version)'
    echo '== glibc'; dpkg -s libc6 | grep ^Version
    echo '== gstreamer'; gst-inspect-1.0 --version | head -2
    export GST_REGISTRY=/tmp/fresh-registry.bin
    echo '== plugin'; gst-inspect-1.0 libuvch264src
    echo '== blacklist'; gst-inspect-1.0 -b | tail -3
  "
