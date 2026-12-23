#!/usr/bin/env bash
# Copyright © 2026 LudaLunizz
# SPDX-License-Identifier: GPL-3.0-or-later

# Build and install Tempus for the current user (Linux only).
#
#   ./install.sh                 build release (or take the built ./tempus of a release
#                                tarball), install binary, menu entry, icon, notes autostart
#   ./install.sh --no-autostart  same, without reopening sticky notes at login
#   ./install.sh --uninstall     remove what this script installed (your data stays)
#
# Installs to ~/.local/bin, ~/.local/share/applications, ~/.local/share/icons, ~/.config/autostart.
# Data lives in ~/.local/share/tempus. The only time this script touches it: an install from
# before the rename (Planner) is closed and removed, and its data folder moved to tempus.
set -Eeuo pipefail
shopt -s inherit_errexit
trap 'echo "install.sh: failed at line $LINENO" >&2' ERR

cd "$(dirname "$(readlink -f "$0")")"
BIN_DIR="${XDG_BIN_HOME:-$HOME/.local/bin}"
DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"
CONFIG_HOME="${XDG_CONFIG_HOME:-$HOME/.config}"
APPS="$DATA_HOME/applications"
ICONS="$DATA_HOME/icons/hicolor/scalable/apps"
AUTOSTART="$CONFIG_HOME/autostart"

case "${1:-}" in
  ""|--no-autostart|--uninstall) ;;
  *) echo "usage: $0 [--no-autostart | --uninstall]" >&2; exit 2 ;;
esac
if [ "$#" -gt 1 ]; then echo "usage: $0 [--no-autostart | --uninstall]" >&2; exit 2; fi

if [ "${1:-}" = --uninstall ]; then
  rm -fv "$BIN_DIR/tempus" "$APPS/tempus.desktop" "$ICONS/tempus.svg" "$AUTOSTART/tempus-notes.desktop"
  echo "Removed. Your data in $DATA_HOME/tempus is kept."
  exit 0
fi

if [ -f Cargo.toml ]; then
  command -v cargo >/dev/null || { echo "cargo not found: install Rust from https://rustup.rs" >&2; exit 1; }
  JOBS="${JOBS:-$(( $(nproc) > 10 ? 10 : $(nproc) ))}"
  # refuse to install with a known-vulnerable dependency (local RustSec copy, offline);
  # skipped when cargo-deny is not installed, or has no local copy of the database yet
  # (that failed as if a vulnerable dependency had been found)
  if cargo deny --version >/dev/null 2>&1; then
    if [ -d "${CARGO_HOME:-$HOME/.cargo}/advisory-dbs" ]; then
      cargo deny --offline check advisories sources || { echo "install.sh: dependency check failed (scripts/security-check.sh)" >&2; exit 1; }
    else
      echo "install.sh: no local advisory database yet (run: cargo deny fetch); dependency check skipped" >&2
    fi
  fi
  cargo build --release --locked -j "$JOBS"
  TARGET_DIR="$(cargo metadata --format-version 1 --no-deps | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')"
  BUILT="$TARGET_DIR/release/tempus"
elif [ -x ./tempus ]; then
  # the release tarball: the binary is built already, there is no source to build
  BUILT=./tempus
else
  echo "install.sh: neither the source (Cargo.toml) nor a built ./tempus here" >&2; exit 1
fi

# once, from the old name: close its windows (they save first), remove its files, then move
# the data folder; the key follows by itself on the first start
# (only our own old binary: every build carries its file-format tag)
if [ -x "$BIN_DIR/planner" ] && grep -qaF planner-file-v "$BIN_DIR/planner"; then
  "$BIN_DIR/planner" quit || true
  rm -f "$BIN_DIR/planner" "$APPS/planner.desktop" "$ICONS/planner.svg" "$AUTOSTART/planner-notes.desktop"
  echo "Removed the old Planner install."
fi
if [ -z "${TEMPUS_DATA_DIR:-}" ] && [ ! -e "$DATA_HOME/tempus" ] && [ -f "$DATA_HOME/planner/keycheck.bin" ]; then
  if pgrep -u "$(id -u)" -x planner >/dev/null; then
    echo "install.sh: Planner still runs; data left in $DATA_HOME/planner (Tempus uses it there until it is moved)" >&2
  else
    mv "$DATA_HOME/planner" "$DATA_HOME/tempus"
    echo "Moved your data to $DATA_HOME/tempus."
  fi
fi
mkdir -p "$BIN_DIR" "$APPS" "$ICONS"
install -m 0755 "$BUILT" "$BIN_DIR/tempus"
# absolute Exec paths: login sessions do not always have ~/.local/bin on PATH.
# A path with a space or another special character is quoted and escaped the way the
# desktop entry spec asks (a bare one would be split into two words, or break sed)
exec_path() {
  local p="$BIN_DIR/tempus"
  case "$p" in
    *[!A-Za-z0-9/._+-]*)
      p=${p//\\/\\\\\\\\}; p=${p//\"/\\\\\"}; p=${p//\$/\\\\\$}; p=${p//\`/\\\\\`}; p=${p//%/%%}
      printf '"%s"' "$p" ;;
    *) printf '%s' "$p" ;;
  esac
}
with_exec_path() {
  local line q
  q="$(exec_path)"
  while IFS= read -r line || [ -n "$line" ]; do
    case "$line" in
      Exec=tempus*) printf '%s\n' "Exec=$q${line#Exec=tempus}" ;;
      *) printf '%s\n' "$line" ;;
    esac
  done < "$1"
}
with_exec_path packaging/tempus.desktop > "$APPS/tempus.desktop"
install -m 0644 assets/tempus.svg "$ICONS/tempus.svg"
if [ "${1:-}" != --no-autostart ]; then
  mkdir -p "$AUTOSTART"
  with_exec_path packaging/tempus-notes-autostart.desktop > "$AUTOSTART/tempus-notes.desktop"
  echo "Sticky notes reopen at login ($AUTOSTART/tempus-notes.desktop)."
elif [ -e "$AUTOSTART/tempus-notes.desktop" ]; then
  # an earlier install put it there: --no-autostart means the notes no longer reopen
  rm -f "$AUTOSTART/tempus-notes.desktop"
  echo "Removed the login entry for the sticky notes ($AUTOSTART/tempus-notes.desktop)."
fi
command -v update-desktop-database >/dev/null && update-desktop-database -q "$APPS" || true
command -v gtk-update-icon-cache >/dev/null && gtk-update-icon-cache -q -t "$DATA_HOME/icons/hicolor" || true
echo "Installed $BIN_DIR/tempus ($("$BIN_DIR/tempus" --version))."
