<!--
SPDX-FileCopyrightText: Copyright 2026  Heinz Wiesinger, Amsterdam, The Netherlands
SPDX-License-Identifier: GPL-3.0-or-later
-->

# 0020 — Release binaries

**Status:** accepted (2026-11-29). Built by the pull request's run of
`release.yml`; not yet released from a tag.

## Context

0018 left distributions' builds to the packagers, from the tag's source
and `vendor.tar.xz`, and made no binaries. Most Rust GUI apps on GitHub
(Alacritty, Halloy, Helix, Zed among them) attach tarballs of their
binaries for Linux to each release, for whoever doesn't wait for a
package; the first release should too. The usual tools for it,
cargo-dist and cargo-release, expect one workspace with one binary in
`bin/`. Ren has two workspaces and a helper in `libexec/ren/`, and
`just install` already lays them out.

## Decision

A workflow, `release.yml`, for tags `v*`, that runs the `justfile`'s
recipes:

- **`just release-check TAG`** (`scripts/release-check.sh`): the tag is
  `v` and the version, and the version is the same in `Cargo.toml`, the
  helper's `Cargo.toml` and the newest release of the AppStream metadata.
  A release whose metadata wasn't updated stops here.
- **`just dist`** (`scripts/dist.sh`) on each architecture's runner,
  x86_64 and aarch64: `just build`, then `just rootdir=… prefix=/
  install` into `ren-VERSION-linux-ARCH/`, packed with xz. The layout is
  0018's (`bin/ren`, `libexec/ren/ren-servo`, `share/…`), so it unpacks
  into any prefix (`tar -xf … --strip-components=1 -C ~/.local`), Ren
  finds its helper (`../libexec/ren/`), and the desktop finds the
  `.desktop` file and the icons if the prefix is one of its data
  directories. The files have the time of the tag's commit and belong to
  root.
- **`just dist-vendor`**: 0018's `vendor.tar.xz`, as
  `ren-VERSION-vendor.tar.xz` (`just build-vendored FILE` takes it by
  that name).
- A last job, which runs none of the crates' code, writes `SHA256SUMS`,
  attests the tarballs' build provenance (`gh attestation verify FILE
  --repo pprkut/ren`) and makes a **draft** release with GitHub's notes,
  for the maintainer to read, complete and publish. A version with a
  `-` (`0.2.0-rc.1`) is marked as a pre-release.

Details:

- **Ubuntu 22.04's runners**, for glibc 2.35: the binaries need
  nothing newer, so they run on Ubuntu 22.04, Debian 12, Fedora 36 and
  newer. Built on the desktop (glibc 2.43) they wouldn't run on any of
  them. The job's summary lists the newest glibc symbol and the
  libraries each binary needs (fontconfig, freetype, zlib, libstdc++ for
  the helper; the display's libraries are loaded at runtime).
- **Native runners** for aarch64 (`ubuntu-22.04-arm`), not a cross
  build: SpiderMonkey and the C libraries would need a cross toolchain,
  and the native runners are free for public repositories. mozjs_sys
  links SpiderMonkey's prebuilt archive for both (from servo/mozjs's
  release, as in every other build).
- **No build cache:** a release is built from the tag alone, and zizmor
  warns of caches in workflows that publish.
- **Pull requests** that change the workflow, the scripts or the
  `justfile` run it without the last job: the tarballs are the run's
  artifacts for a week, to try out.

Not now:

- **Flatpak, AppImage, Snap:** each is a packaging of its own, with its
  runtime and its review (Flathub). The tarballs and the AppStream
  metadata are what they'd start from.
- **Signing with a key of the maintainer's:** the attestations tie each
  tarball to the workflow's run and the tag's commit, without a key to
  keep.

## Releasing

1. Update the AppStream metadata's release (version, date, `type`, the
   notes; #76) and, for a new version, the version in both `Cargo.toml`
   files and the lock files (`cargo update -w`, `cd crates/ren-servo &&
   cargo update -w`). `just release-check` checks them.
2. Tag `master` with the version (`git tag -s v0.1.0`) and push the tag.
3. When `release.yml` has run, read the draft release, add what the
   notes miss, and publish it.
