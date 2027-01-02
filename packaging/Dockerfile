# SPDX-FileCopyrightText: 2026 Paul Golmann and contributors
# SPDX-License-Identifier: LGPL-2.1-or-later
# Debian trixie build environment (glibc 2.41, GStreamer 1.26). The GStreamer
# development packages of two architectures cannot be installed side by side,
# so one image is built per target: DEBARCH=amd64 (native) or arm64 (cross).
FROM rust:1.100.0-slim-trixie
ARG DEBARCH=amd64
RUN set -e; \
    if [ "$DEBARCH" = arm64 ]; then \
      dpkg --add-architecture arm64; \
      extra="gcc-aarch64-linux-gnu libc6-dev-arm64-cross binutils-aarch64-linux-gnu"; \
    fi; \
    apt-get update; \
    apt-get install -y --no-install-recommends pkg-config dpkg-dev binutils file $extra \
      libgstreamer1.0-dev:$DEBARCH libusb-1.0-0-dev:$DEBARCH; \
    rm -rf /var/lib/apt/lists/*; \
    if [ "$DEBARCH" = arm64 ]; then rustup target add aarch64-unknown-linux-gnu; fi
