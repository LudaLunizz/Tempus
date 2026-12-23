#!/usr/bin/env bash
# Copyright © 2026 LudaLunizz
# SPDX-License-Identifier: GPL-3.0-or-later

# The unsafe policy, checked instead of trusted (offline, no build needed):
#   1. every module outside ALLOWED says #![forbid(unsafe_code)]
#   2. a module in ALLOWED does not forbid it (the list has no stale names)
#   3. README.md and Cargo.toml name exactly the modules in ALLOWED
#   4. #[global_allocator] appears only in main.rs and lib.rs (the test binary), once each
# The compiler enforces the forbid; this script keeps the list, the docs and the allocator honest.
set -Eeuo pipefail
cd "$(dirname "$(readlink -f "$0")")/.."

# modules that may contain `unsafe` (syscalls, GL, the allocator); change here, README.md and Cargo.toml together
ALLOWED=(boot chat crypt lib quit sky videoplay wipe)

fail=0
bad() { echo "unsafe-policy: $*" >&2; fail=1; }
allowed() { local m; for m in "${ALLOWED[@]}"; do [ "$m" = "$1" ] && return 0; done; return 1; }

for f in src/*.rs; do
  m=$(basename "$f" .rs)
  if allowed "$m"; then
    grep -q '^#!\[forbid(unsafe_code)\]' "$f" && bad "$f forbids unsafe code but is on the allowed list"
  else
    grep -q '^#!\[forbid(unsafe_code)\]' "$f" || bad "$f is not on the allowed list and has no #![forbid(unsafe_code)]"
  fi
done
for m in "${ALLOWED[@]}"; do [ -f "src/$m.rs" ] || bad "allowed module src/$m.rs does not exist"; done

# docs: README paragraph and Cargo.toml comment must list the same modules
readme=$(grep -F -A1 '`unsafe` code only in' README.md || true)
cargo=$(grep -F 'unsafe only in' Cargo.toml || true)
[ -n "$readme" ] || bad "README.md has no '\`unsafe\` code only in' paragraph"
[ -n "$cargo" ] || bad "Cargo.toml has no 'unsafe only in' comment"
for m in "${ALLOWED[@]}"; do
  grep -qF "\`$m\`" <<<"$readme" || bad "README.md does not list \`$m\`"
done
# Cargo.toml's a/b/c list, compared whole: a substring test let a stale or extra name
# ("skybox", a module no longer allowed) pass
cargo_list=$(sed -nE 's/.*unsafe only in ([a-z0-9_/]+).*/\1/p' <<<"$cargo" | tr '/' '\n' | sort | tr '\n' ' ')
want=$(printf '%s\n' "${ALLOWED[@]}" | sort | tr '\n' ' ')
[ "$cargo_list" = "$want" ] || bad "Cargo.toml lists '$cargo_list', the allowed list is '$want'"

listed=$(grep -o '`[a-z0-9_]*`' <<<"$readme" | tr -d '`' | grep -v -x -e unsafe -e SAFETY -e forbid || true)
for m in $listed; do
  allowed "$m" || [ ! -f "src/$m.rs" ] || bad "README.md lists \`$m\`, which is not on the allowed list"
done

# one allocator per binary: the program's and the test binary's
allocs=$(grep -l '^#\[global_allocator\]' src/*.rs | tr '\n' ' ')
[ "$allocs" = "src/lib.rs src/main.rs " ] || bad "#[global_allocator] must be in src/lib.rs and src/main.rs only, found: $allocs"
for f in src/lib.rs src/main.rs; do
  [ "$(grep -c '^#\[global_allocator\]' "$f")" = 1 ] || bad "$f needs exactly one #[global_allocator]"
done

[ "$fail" = 0 ] && echo "unsafe-policy: ok (${#ALLOWED[@]} modules may use unsafe)"
exit "$fail"
