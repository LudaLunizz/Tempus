#!/usr/bin/env bash
# Copyright © 2026 LudaLunizz
# SPDX-License-Identifier: GPL-3.0-or-later

# Supply-chain and code checks, all offline (uses the local RustSec copy):
#   cargo deny   advisories (vulnerable / unmaintained / yanked), licences, crates.io only
#   cargo audit  the same RustSec database, as a second reader of Cargo.lock
#   cargo about  THIRD-PARTY-NOTICES.txt for the release tarball (about.toml, about.hbs)
#   cargo update --dry-run   semver-compatible updates that are waiting (ANSSI LIBS-OUTDATED)
#   cargo clippy             includes undocumented_unsafe_blocks (see Cargo.toml [lints])
# Exit code is non-zero when deny, audit or about find a problem. Updates are only listed.
# SECURITY_ONLINE=1 fetches the advisory database instead of reading the local copy (CI);
# SKIP_CLIPPY=1 leaves clippy to the caller (scripts/check.sh runs it with -D warnings).
set -Eeuo pipefail
cd "$(dirname "$(readlink -f "$0")")/.."
fail=0
if [ "${SECURITY_ONLINE:-}" = 1 ]; then OFFLINE=(); NOFETCH=(); else OFFLINE=(--offline); NOFETCH=(--no-fetch); fi
if cargo deny --version >/dev/null 2>&1; then
  cargo deny "${OFFLINE[@]}" check || fail=1
else
  echo "security-check: cargo-deny not installed (cargo install --locked cargo-deny)" >&2; fail=1
fi
if cargo audit --version >/dev/null 2>&1; then
  # the two unmaintained chrono advisories are explained in deny.toml
  cargo audit "${NOFETCH[@]}" --ignore RUSTSEC-2026-0543 --ignore RUSTSEC-2026-0555 || fail=1
else
  # missing, it left the gate "all green" with one of the two advisory readers never run
  echo "security-check: cargo-audit not installed (cargo install --locked cargo-audit)" >&2; fail=1
fi
if cargo about --version >/dev/null 2>&1; then
  # release.yml makes the notices the same way; a licence file that no longer matches its
  # checksum in about.toml is only a warning to cargo-about, so any warning fails here
  if ! about=$(cargo about generate --locked "${OFFLINE[@]}" --fail about.hbs 2>&1 >/dev/null) ||
     grep -q -E "WARN|ERROR" <<<"$about"; then
    echo "$about" >&2; echo "security-check: third-party notices failed (about.toml)" >&2; fail=1
  fi
else
  echo "security-check: cargo-about not installed (cargo install --locked --features cli cargo-about)" >&2; fail=1
fi
echo "--- updates waiting (cargo update to take them):"
# a cargo that failed (no local index, no network) said "none" here: say it could not check
if upd=$(cargo update --dry-run "${OFFLINE[@]}" 2>&1); then
  grep -E "^\s+(Updating|Locking|Adding|Removing) [a-z]" <<<"$upd" || echo "none"
else
  echo "could not check (cargo update --dry-run failed):"; tail -n 3 <<<"$upd"
fi
if [ "${SKIP_CLIPPY:-}" != 1 ]; then
  # clippy's own exit code counts: under pipefail the old `| grep … && fail=1 || true`
  # swallowed it, so a compile error or a denied lint passed
  if ! lint=$(cargo clippy --locked --all-targets -j "${JOBS:-10}" -q 2>&1); then
    fail=1
  fi
  if grep -E "safety comment|^error" <<<"$lint"; then fail=1; fi
fi
exit $fail
