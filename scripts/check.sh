#!/usr/bin/env bash
# Copyright © 2026 LudaLunizz
# SPDX-License-Identifier: GPL-3.0-or-later

# The one gate. Pre-commit hook, CI and release all run this, so they cannot disagree.
#
#   scripts/check.sh           everything: unsafe policy, tests (twice, in two time zones), clippy -D warnings, security-check.sh
#   scripts/check.sh --fast    unsafe policy + clippy -D warnings (the pre-commit hook)
#
# Not here on purpose: cargo fmt (the code has its own layout, see CONTRIBUTING.md).
# SECURITY_ONLINE=1 lets cargo-deny and cargo-audit fetch the advisory database (CI);
# without it they read the local copy.
set -Eeuo pipefail
cd "$(dirname "$(readlink -f "$0")")/.."

case "${1:-}" in
  ""|--fast) ;;
  *) echo "usage: $0 [--fast]" >&2; exit 2 ;;
esac
JOBS="${JOBS:-$(( $(nproc) > 10 ? 10 : $(nproc) ))}"
trap 'echo "check.sh: failed at: $BASH_COMMAND" >&2' ERR

step() { echo; echo "== $*"; }

step "unsafe policy"
scripts/unsafe-policy.sh

if [ "${1:-}" != --fast ]; then
  step "tests"
  cargo test --locked -j "$JOBS"
  # again in a zone far from the usual ones: a test that assumes the machine's zone fails here
  step "tests (TZ=Pacific/Auckland)"
  TZ=Pacific/Auckland cargo test --locked -j "$JOBS"
fi

step "clippy (warnings are errors)"
cargo clippy --locked --all-targets -j "$JOBS" -- -D warnings

if [ "${1:-}" != --fast ]; then
  step "supply chain (scripts/security-check.sh)"
  SKIP_CLIPPY=1 scripts/security-check.sh
fi

echo; echo "check.sh: all green"
