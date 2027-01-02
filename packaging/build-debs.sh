#!/bin/sh
# SPDX-FileCopyrightText: 2026 Paul Golmann and contributors
# SPDX-License-Identifier: LGPL-2.1-or-later
# Host side: build the image and both packages. Usage:
#   packaging/build-debs.sh <version> <out-dir> <cargo-cache-dir>
set -eu
VERSION=$1
OUT=$2
CACHE=$3
HERE=$(cd "$(dirname "$0")" && pwd)
SRC=$(dirname "$HERE")
mkdir -p "$OUT" "$CACHE/registry" "$CACHE/target"
for ARCH in arm64 amd64; do
  IMAGE=uvcsrc-rs-build:trixie-$ARCH
  docker build --build-arg DEBARCH=$ARCH -t "$IMAGE" "$HERE"
  docker run --rm --name "uvcsrc-rs-deb-$ARCH-$$" \
    -u "$(id -u):$(id -g)" \
    -v "$SRC:/src:ro" -v "$OUT:/out" \
    -v "$CACHE/registry:/cargo/registry" -v "$CACHE/target:/target" \
    -e CARGO_HOME=/cargo -e CARGO_TARGET_DIR=/target -e HOME=/tmp \
    -e RUSTUP_HOME=/usr/local/rustup \
    --entrypoint sh "$IMAGE" -c "cp -r /usr/local/cargo/bin /cargo/ 2>/dev/null; PATH=/usr/local/cargo/bin:\$PATH /src/packaging/make-deb.sh $ARCH $VERSION"
done
