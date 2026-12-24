# Architecture

How Tempus is put together, what it promises, and what is known to fall short. The
[README](../README.md) says what it does; [CONTRIBUTING](../CONTRIBUTING.md) says how to build and check it.

This file is checked, not just read: the `unsafe` rules below are enforced by
`scripts/unsafe-policy.sh`, which `scripts/check.sh`, the pre-commit hook and CI all run. Everything
else is as true as its "Pinned by" line says. Change code and this file in the same commit.

## Status

| Area | State |
|---|---|
| Platform | Linux only; X11 or XWayland first, GNOME keyring, amdgpu sysfs for the GPU check |
| Gate | `scripts/check.sh` (pre-commit hook, CI and release use it) |
| Tests | 290 inline unit tests (4 ignored); no integration, multi-process, crash or GUI test yet |
| Errors | `Result<_, String>`, `io::Error::other`, three small enums; no shared error type yet |
| Layout | flat `src/`; several files over 1,000 lines mix model, logic and drawing |

Known gaps are listed at the end.

## Processes

One dashboard process and one process per sticky note. They share one data folder
(`$TEMPUS_DATA_DIR` or `~/.local/share/tempus`), a file lock (`dashboard.lock`) and a Unix socket
(`dashboard.sock`). There is no server and no daemon. A second start of the dashboard asks the running
one to show itself over the socket and exits.

## Where things live

| Path | Role |
|---|---|
| `src/main.rs`, `src/lib.rs` | the binary (a thin wrapper) and the library: command line, single-instance start, no-core-dump setting |
| `src/dashboard.rs`, `src/layout.rs`, `src/theme.rs`, `src/sky.rs`, `src/icons.rs` | the window, the free card layout, colours, the shader backdrop, painted icons |
| `src/store.rs` | data model and on-disk storage: paths, atomic writes, settings, notes, damaged-file handling |
| `src/crypt.rs`, `src/stream.rs`, `src/secure.rs`, `src/wipe.rs` | keyring data key, name-bound file encryption, chunked sealed files, vault key derivation, the wiping allocator |
| `src/photos.rs`, `src/sealed.rs`, `src/cardlock.rs`, `src/videoplay.rs`, `src/traces.rs` | photo safe, sealed documents, card locks, playing a safe's video without a plain copy, wiping desktop traces |
| `src/notes.rs`, `src/x11.rs`, `src/quit.rs` | sticky notes (one process each), X11 window helpers, closing every window at once |
| `src/calendar.rs`, `src/schedule.rs`, `src/eds.rs`, `src/timer.rs` | almanac and year view, follow-ups, GNOME calendar files, countdown timer |
| `src/feeds.rs`, `src/trades.rs`, `src/exchanges.rs`, `src/import.rs` | news and weather, the price card and trade log, exchange price feeds, reading exchange CSV exports |
| `src/chat.rs`, `src/plugin.rs` | the chat box talking to a local AI CLI, the one-card plugin hook |
| `src/boot.rs`, `src/gpu.rs` | boot clock for suspend-proof timers, GPU load check |
| `scripts/` | `check.sh` (the gate), `unsafe-policy.sh`, `security-check.sh`, `sign-release.sh` |

## Invariants

What must stay true. "Pinned by" names the test that fails when it breaks; "Not pinned" means nothing
fails yet, which is a gap, not a pass.

1. **`unsafe` only where the list says.** Only `boot`, `chat`, `crypt`, `lib`, `quit`, `sky`,
   `videoplay` and `wipe` may contain it; every other module has `#![forbid(unsafe_code)]`; every
   block has a `SAFETY` comment. Pinned by `scripts/unsafe-policy.sh` and clippy's
   `undocumented_unsafe_blocks` (run by `scripts/check.sh`).
2. **Two allocators declared, one each.** `main.rs` installs the wiping allocator, and `lib.rs`
   installs it for the test binary. Pinned by `scripts/unsafe-policy.sh`.
3. **Every data file saved is encrypted and bound to its file name** (the lock files, the socket
   and the two chime sounds hold no data and are not), except that `photos/` and `sealed/` use
   their own passwords instead of the keyring key. A file copied under another name does not open.
   The name in that binding, the key-check text and the stream and seal format tags still say
   `planner` (the name before Tempus): changing them would leave existing data unreadable.
   Pinned by `crypt::tests::files_are_bound_to_their_name`, `sealed::tests::documents_are_bound_to_their_name`.
4. **Writes are atomic** (temp file, then rename); a stale temp file is swept, never read as data.
   Pinned by `store::tests::atomic_roundtrip_and_damaged_file`, `stale_temp_files_are_recognised`.
   Not pinned: a crash between the steps of a write (no crash test yet).
5. **A file that cannot be read is moved aside, never overwritten or deleted.** The copy is called
   `<name>.damaged-<time>`. Pinned by `store::tests::damaged_copies_are_never_overwritten`.
6. **Keys written by a newer build survive an older one.** Pinned by
   `store::tests::keys_of_a_newer_build_are_written_back`, `newer_keys_of_notes_and_planned_dates_survive`.
7. **Each file has one writer.** `planner.json` and `chat.json` are written by the dashboard only; a note
   file only by its own process. Not pinned.
8. **One dashboard at a time.** The lock file is held for the life of the process; a second start raises
   the first. Not pinned (no multi-process test yet).
9. **No core dumps.** The core size limit is set to 0 at start, so a crash cannot leave the unlocked key
   in a dump (`lib.rs`, the `setrlimit` call). Not pinned.
10. **Freed blocks are zeroed while secrets are read** (`wipe::wiping`). Pinned only for the data
    surviving a wipe (`wipe::tests::growing_and_parsing_inside_a_wipe_keep_the_data`); nothing checks
    that the bytes are zero when freed. Not pinned.
11. **Dependencies come from crates.io only, with no known vulnerability** (`deny.toml`; when
    cargo-deny and its local advisory database are there, `install.sh` refuses to build otherwise,
    else it builds and says the check was skipped). Pinned by `scripts/check.sh` through
    `scripts/security-check.sh`.
12. **Release tarballs name the third-party code in the binary** (`THIRD-PARTY-NOTICES.txt`: every crate,
    font and bundled C library with its licence text, made by cargo-about from `about.toml`). Pinned by
    `scripts/check.sh` through `scripts/security-check.sh`, where any cargo-about warning fails.

## Known gaps

- Files over 1,000 lines that carry model, logic and drawing together: `trades.rs`, `dashboard.rs`,
  `photos.rs`, `eds.rs`, `layout.rs`, `store.rs`, `chat.rs`. The `Dashboard` struct has about 50 fields.
- No shared error type; `OpenError` exists twice (`photos.rs`, `sealed.rs`), and there are many
  `unwrap`/`expect` calls.
- The vault header is unwrapped by two near-identical functions (`photos.rs` `header_key`, `sealed.rs`
  `master_key`).
- No multi-process, socket, crash-step or GUI tests; the hand-written command line parser is barely tested.
- Linux and GNOME only.
