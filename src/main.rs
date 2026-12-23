// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! Tempus: a dashboard planner for the Linux desktop (the binary; the code is in the library).

#![forbid(unsafe_code)]

/// glibc's allocator, wiping what is freed during secret reads (see `tempus::wipe`).
#[global_allocator]
static ALLOC: tempus::wipe::WipeAlloc = tempus::wipe::WipeAlloc;

fn main() {
    tempus::run_cli(None);
}
