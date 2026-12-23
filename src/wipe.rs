// Copyright © 2026 LudaLunizz
// SPDX-License-Identifier: GPL-3.0-or-later

//! The program's allocator: glibc's (`System`), except that a block freed while
//! [`wiping`] runs on this thread is zeroed first.
//!
//! Why: serde_json copies every string that has an escape ("\n" in a note, a `"` in a
//! password) into its own scratch buffer, which grows (the old block is freed as it
//! is) and is dropped at the end, all unwiped. Reading the sealed documents
//! or any other secret would leave that plain text in freed heap memory,
//! next to the `Zeroizing` buffers that are wiped. Wrapping those reads in [`wiping`]
//! wipes every block freed meanwhile, the scratch buffer's included.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    // const and without Drop: no allocation and no destructor, so it is safe to read
    // from inside the allocator
    static DEPTH: Cell<u32> = const { Cell::new(0) };
}

fn on() -> bool {
    // try_with: while a thread ends its slot can already be gone
    DEPTH.try_with(|d| d.get() > 0).unwrap_or(false)
}

/// Runs `f`; every heap block freed on this thread meanwhile is zeroed before it goes
/// back to glibc. Nests.
pub fn wiping<R>(f: impl FnOnce() -> R) -> R {
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
        }
    }
    DEPTH.with(|d| d.set(d.get() + 1));
    let _g = Guard;
    f()
}

pub struct WipeAlloc;

/// Zero `len` bytes at `p` (volatile writes: never optimised away).
///
/// # Safety
/// `p` must be valid for writes of `len` bytes.
unsafe fn zero(p: *mut u8, len: usize) {
    // byte by byte through the raw pointer: no `&mut [u8]` over bytes that may never
    // have been written; volatile, so the stores before the free are not dropped
    for i in 0..len {
        // SAFETY: the caller hands a live block of `len` bytes that it owns
        unsafe { std::ptr::write_volatile(p.add(i), 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

// SAFETY: every call goes to `System` with the caller's own layout; the wipe mode only
// adds writes to a block that is still owned (before it is freed), and its realloc
// keeps the contract: a new block of the new size and the same alignment, the old
// contents copied, the old block freed only on success (left as it was on failure).
unsafe impl GlobalAlloc for WipeAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: same contract as ours
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: same contract as ours
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if on() {
            // SAFETY: `ptr` is a live block of `layout.size()` bytes until freed below
            unsafe { zero(ptr, layout.size()) };
        }
        // SAFETY: same contract as ours
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if !on() {
            // SAFETY: same contract as ours
            return unsafe { System.realloc(ptr, layout, new_size) };
        }
        // glibc's realloc may move the data and free the old block unwiped: move it here
        // SAFETY: the caller guarantees new_size, rounded up to the alignment, fits isize
        let new_layout = unsafe { Layout::from_size_align_unchecked(new_size, layout.align()) };
        // SAFETY: new_size is non-zero (realloc's contract)
        let new = unsafe { System.alloc(new_layout) };
        if !new.is_null() {
            // SAFETY: both blocks are live and distinct; the copy fits in both
            unsafe {
                std::ptr::copy_nonoverlapping(ptr, new, layout.size().min(new_size));
                zero(ptr, layout.size());
                System.dealloc(ptr, layout);
            }
        }
        new
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn growing_and_parsing_inside_a_wipe_keep_the_data() {
        let v = wiping(|| {
            let mut v = Vec::new();
            for i in 0..100_000u32 {
                v.push(i);
            }
            v
        });
        assert!(v.iter().enumerate().all(|(i, x)| *x == i as u32));
        let s: String = wiping(|| wiping(|| serde_json::from_str(r#""a\nb\"c""#).unwrap()));
        assert_eq!(s, "a\nb\"c");
        assert!(!on(), "the depth is back to zero");
    }
}
