#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright 2026  Heinz Wiesinger, Amsterdam, The Netherlands
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Makes a release's files in dist/ (DIST_DIR):
#
#   ren-VERSION-linux-ARCH.tar.xz  ren and its Servo helper, built for this
#                                  machine (`just build`) and laid out as
#                                  `just install` installs them, under
#                                  ren-VERSION-linux-ARCH/: bin/ren,
#                                  libexec/ren/ren-servo, share/...
#   ren-VERSION-vendor.tar.xz      with --vendor instead: the crates of
#                                  both workspaces (`just vendor`)
#
# The tarball's files have the time of the last commit
# (SOURCE_DATE_EPOCH) and belong to root.
#
# Usage: scripts/dist.sh [--vendor]

set -euo pipefail

cd "$(dirname "$0")/.."
out=${DIST_DIR:-dist}
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
[[ -n "$version" ]] || { echo "no version in Cargo.toml" >&2; exit 1; }
mkdir -p "$out"

if [[ "${1:-}" == --vendor ]]; then
    just vendor
    mv vendor.tar.xz "$out/ren-$version-vendor.tar.xz"
    ls -l "$out/ren-$version-vendor.tar.xz"
    exit
fi

name=ren-$version-linux-$(uname -m)
epoch=${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct)}

just build
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
just rootdir="$work/$name" prefix=/ install
tar -C "$work" --sort=name --mtime="@$epoch" --owner=0 --group=0 --numeric-owner \
    -cf - "$name" | xz -T0 -9 > "$out/$name.tar.xz"
ls -l "$out/$name.tar.xz"
