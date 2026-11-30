#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright 2026  Heinz Wiesinger, Amsterdam, The Netherlands
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Checks that the version is the same everywhere it's written: ren's
# Cargo.toml, the Servo helper's, the newest release in the AppStream
# metadata and, if given, the tag (v and the version). Prints the version.
#
# Usage: scripts/release-check.sh [TAG]

set -euo pipefail

cd "$(dirname "$0")/.."
version() {
    sed -n 's/^version = "\(.*\)"/\1/p' "$1" | head -n 1
}
version=$(version Cargo.toml)
helper=$(version crates/ren-servo/Cargo.toml)
metainfo=$(grep -o -m 1 '<release version="[^"]*"' data/io.github.pprkut.ren.metainfo.xml \
    | cut -d'"' -f2 || true)

failed=false
fail() {
    echo "$1" >&2
    failed=true
}
[[ -n "$version" ]] || fail "no version in Cargo.toml"
[[ "$helper" == "$version" ]] \
    || fail "crates/ren-servo/Cargo.toml has version $helper, Cargo.toml $version"
if [[ -z "$metainfo" ]]; then
    fail "no <release version=\"...\"> in the AppStream metadata"
elif [[ "$metainfo" != "$version" ]]; then
    fail "the AppStream metadata's newest release is $metainfo, Cargo.toml's version $version"
fi
if [[ -n "${1:-}" && "$1" != "v$version" ]]; then
    fail "the tag $1 isn't v$version"
fi
if $failed; then
    exit 1
fi
echo "$version"
