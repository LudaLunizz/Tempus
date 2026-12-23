#!/usr/bin/env bash
# Copyright © 2026 LudaLunizz
# SPDX-License-Identifier: GPL-3.0-or-later

# Sign a finished release: check the tarball against SHA256SUMS.txt, sign SHA256SUMS.txt with the
# maintainer's minisign key (password-protected, kept on the maintainer's machine only, never on
# GitHub), check the signature against minisign.pub in this repo, and upload
# SHA256SUMS.txt.minisig to the release.
#
#   scripts/sign-release.sh v0.20.16
#
# Run it on the draft the release workflow leaves, then publish, so the release is never out
# unsigned (if gh cannot find the draft by its tag, publish first and run this at once).
# TEMPUS_SIGNING_KEY overrides the key path.
set -Eeuo pipefail
tag=${1:?usage: scripts/sign-release.sh vX.Y.Z}
repo=LudaLunizz/Tempus
key=${TEMPUS_SIGNING_KEY:-$HOME/.config/tempus-release/minisign.key}
pub="$(cd "$(dirname "$(readlink -f "$0")")/.." && pwd)/minisign.pub"
command -v minisign >/dev/null || { echo "minisign is not installed" >&2; exit 1; }
[ -f "$key" ] || { echo "no signing key at $key" >&2; exit 1; }
[ -f "$pub" ] || { echo "no minisign.pub in the repo" >&2; exit 1; }

dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
gh release download "$tag" --repo "$repo" --dir "$dir" --pattern 'tempus-*.tar.gz' --pattern SHA256SUMS.txt
cd "$dir"
sha256sum -c SHA256SUMS.txt
minisign -S -s "$key" -m SHA256SUMS.txt -t "Tempus $tag: SHA256SUMS.txt"
minisign -V -p "$pub" -m SHA256SUMS.txt
gh release upload "$tag" SHA256SUMS.txt.minisig --repo "$repo" --clobber
echo "signed $tag: SHA256SUMS.txt.minisig uploaded"
