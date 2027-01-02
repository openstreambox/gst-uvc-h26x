#!/bin/sh
# SPDX-FileCopyrightText: 2026 Paul Golmann and contributors
# SPDX-License-Identifier: LGPL-2.1-or-later
# Compares packaging/copyright with what is linked into the packages: the
# crates in Cargo.lock for both architectures, without macros and build tools,
# and the Rust release in packaging/Dockerfile. It sees names and versions
# only, so read the licence files of a new version before you list it.
# Usage: copyright-check.sh
set -eu
cd "$(dirname "$0")/.."
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
for TARGET in x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu; do
  cargo tree --color never --locked -e normal,no-proc-macro --target "$TARGET" --prefix none -f '{p}' > "$TMP/tree"
  # The first line is the plugin itself. Brackets hold the folder of a crate,
  # its repository, or (*) for one that came before.
  sed '1d; s/ (.*//; s/ v/ /' "$TMP/tree" >> "$TMP/crates"
done
{
  sort -u "$TMP/crates"
  sed -n 's/^FROM rust:\([0-9.]*\)-.*/Rust \1/p' packaging/Dockerfile
} > "$TMP/linked"
{
  sed -n '/^1\. Crates/,/^2\. /s/^  \([^ ]* [0-9][^ ]*\)  *(c) .*/\1/p' packaging/copyright | sort
  sed -n 's/^2\. .*, \(Rust [0-9.]*\)$/\1/p' packaging/copyright
} > "$TMP/listed"
diff -U0 --label 'listed in packaging/copyright' --label 'linked into the packages' "$TMP/listed" "$TMP/linked"
