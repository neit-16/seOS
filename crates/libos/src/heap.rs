//! Program heap: dlmalloc over pages `init` maps on `GROW`. When `init` has no more
//! for this program (its share, ADR-39), allocation fails (`try_reserve` reports it; plain
//! allocations abort through the panic handler).
//!
//! ADR-39: memory goes back. When dlmalloc frees more than `SLACK` at the top of
//! the heap, the 2 MiB pieces beyond `SLACK` go back to `init` (`SHRINK`); the slack stays
//! mapped and serves the next growth without a call to `init`.

use core::alloc::{GlobalAlloc, Layout};
use core::cell::RefCell;
use core::ptr;
use core::sync::atomic::{AtomicUsize, Ordering};

use dlmalloc::Dlmalloc;

struct Pages;

/// `init` maps whole 2 MiB pieces of a `GROW` with one large page each.
const LARGE: usize = 2 << 20;
/// End of what `init` has mapped (an atomic only to be a safe static: programs are
/// single-threaded).
static BRK: AtomicUsize = AtomicUsize::new(abi::HEAP_BASE);
/// Start of the mapped slack dlmalloc gave back (up to `BRK`); `BRK` when there is none.
static SLACK_AT: AtomicUsize = AtomicUsize::new(abi::HEAP_BASE);
/// Freed memory kept mapped at the top, for the next growth: no `SHRINK` then `GROW` again for
/// a program whose use goes up and down by less.
const SLACK: usize = 8 << 20;
/// Set while `realloc` grows dlmalloc's top on purpose: nothing goes back to `init` then.
static GROWING: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// `prefer_large_pages`: the heap grows in 2 MiB pieces from the start.
static LARGE_FIRST: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// For a program that will use more than 2 MiB of heap anyway (`/bin/wasm`): its
/// heap grows in 2 MiB large pages from the start, one CSlot of `init`'s each, instead of 512
/// small ones for the first 2 MiB (ten modules took 8,000 of `init`'s 16,384 CSlots).
pub fn prefer_large_pages() {
    LARGE_FIRST.store(true, Ordering::Relaxed);
}

// SAFETY: hands out fresh, zeroed, mapped memory from init that is never returned twice.
unsafe impl dlmalloc::Allocator for Pages {
    fn alloc(&self, size: usize) -> (*mut u8, usize, u32) {
        let size = size.next_multiple_of(abi::PAGE);
        let (slack_at, brk) = (
            SLACK_AT.load(Ordering::Relaxed),
            BRK.load(Ordering::Relaxed),
        );
        if slack_at < brk {
            // The slack first: it ends dlmalloc's top segment, so the block extends it in place.
            let have = brk - slack_at;
            let more = size.saturating_sub(have).next_multiple_of(LARGE);
            let grown = if more == 0 {
                Ok(brk as *mut u8)
            } else {
                crate::grow(more)
            };
            match grown {
                Ok(p) if p as usize == brk => {
                    // SAFETY: mapped and ours, outside dlmalloc's segments since it gave it back
                    // (dirty: dlmalloc expects zeroed memory from here).
                    unsafe { ptr::write_bytes(slack_at as *mut u8, 0, have.min(size)) };
                    BRK.store(brk + more, Ordering::Relaxed);
                    SLACK_AT.store(slack_at + size, Ordering::Relaxed);
                    return (slack_at as *mut u8, size, 0);
                }
                // shortcut: a growth init did not place right after the slack leaves the slack
                // unused until the program exits (init places 2 MiB pieces in order).
                Ok(p) => {
                    BRK.store(p as usize + more, Ordering::Relaxed);
                    SLACK_AT.store(p as usize + more, Ordering::Relaxed);
                    return (p, more, 0);
                }
                Err(_) => return (ptr::null_mut(), 0, 0),
            }
        }
        // The first 2 MiB come in small pages, as asked (a small program stays small); past
        // them, whole 2 MiB pieces (`init` maps each with one large page, one CSlot) that start
        // on a boundary. A request that crosses the first boundary is cut there: the small head,
        // then large pieces from the boundary, contiguous. Placed past a gap instead, a block
        // growing across it moved, and kept moving (`hog` got half its share).
        // `prefer_large_pages` (`/bin/wasm`, big allocations from the start): the gap, not 500
        // small pages. Exactly `size` when the pool cannot give the rounded amount.
        let brk = BRK.load(Ordering::Relaxed);
        let first = abi::HEAP_BASE + LARGE;
        let large_first = LARGE_FIRST.load(Ordering::Relaxed);
        if !large_first && brk < first && brk + size > first {
            let (head, tail) = (first - brk, (size - (first - brk)).next_multiple_of(LARGE));
            if let Ok(p) = crate::grow(head) {
                BRK.store(p as usize + head, Ordering::Relaxed);
                SLACK_AT.store(p as usize + head, Ordering::Relaxed);
                match crate::grow(tail) {
                    Ok(q) if q as usize == first => {
                        BRK.store(first + tail, Ordering::Relaxed);
                        SLACK_AT.store(first + tail, Ordering::Relaxed);
                        return (p, head + tail, 0);
                    }
                    // shortcut: the head stays mapped, unused, until the program exits.
                    Ok(q) => {
                        BRK.store(q as usize + tail, Ordering::Relaxed);
                        SLACK_AT.store(q as usize + tail, Ordering::Relaxed);
                        return (q, tail, 0);
                    }
                    Err(_) => return (ptr::null_mut(), 0, 0),
                }
            }
        }
        let rounded = if brk >= first || large_first {
            size.next_multiple_of(LARGE)
        } else {
            size
        };
        for len in [rounded, size] {
            if let Ok(p) = crate::grow(len) {
                BRK.store(p as usize + len, Ordering::Relaxed);
                SLACK_AT.store(p as usize + len, Ordering::Relaxed);
                return (p, len, 0);
            }
            if len == size {
                break;
            }
        }
        (ptr::null_mut(), 0, 0)
    }

    fn remap(&self, _ptr: *mut u8, _old: usize, _new: usize, _can_move: bool) -> *mut u8 {
        ptr::null_mut()
    }

    /// dlmalloc gives back `[ptr + new, ptr + old)`, the top of the heap. Whole 2 MiB pieces
    /// beyond `SLACK` go back to `init`; with less than that to give, the answer is no (dlmalloc
    /// tries again once its top grows).
    fn free_part(&self, ptr: *mut u8, old: usize, new: usize) -> bool {
        // `realloc`'s room for a growing block: giving it back made every `Vec` move instead of
        // growing in place, which needs twice its size (`hog` got 17 MiB of its 53).
        if GROWING.load(Ordering::Relaxed) {
            return false;
        }
        let (end, brk) = (ptr as usize + new, BRK.load(Ordering::Relaxed));
        // dlmalloc's top ends where the slack starts (equal to `brk` when there is none).
        if ptr as usize + old != SLACK_AT.load(Ordering::Relaxed) {
            return false;
        }
        // The first 2 MiB (small pages) stay: init frees from a 2 MiB boundary past them.
        let cut = (end.max(abi::HEAP_BASE + LARGE) + SLACK).next_multiple_of(LARGE);
        if cut >= brk {
            return false;
        }
        if crate::shrink(cut).is_err() {
            return false;
        }
        BRK.store(cut, Ordering::Relaxed);
        SLACK_AT.store(end, Ordering::Relaxed);
        true
    }

    fn free(&self, _ptr: *mut u8, _size: usize) -> bool {
        false
    }

    fn can_release_part(&self, _flags: u32) -> bool {
        true
    }

    fn allocates_zeros(&self) -> bool {
        true
    }

    fn page_size(&self) -> usize {
        abi::PAGE
    }
}

struct Heap(RefCell<Dlmalloc<Pages>>);

// SAFETY: programs are single-threaded.
unsafe impl Sync for Heap {}

// SAFETY: forwards to dlmalloc, which upholds the GlobalAlloc contract.
unsafe impl GlobalAlloc for Heap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe { self.0.borrow_mut().malloc(layout.size(), layout.align()) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { self.0.borrow_mut().free(ptr, layout.size(), layout.align()) }
    }

    /// Grows in place when it can. The default (allocate, copy, free) needs the old and the new
    /// block at once, and memory is never given back to `init`: a growing `Vec` ran out of its
    /// 16 MiB pool at under 3 MiB (`hog`).
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let mut dl = self.0.borrow_mut();
        let (old, align) = (layout.size(), layout.align());
        if new_size > old {
            // Grow dlmalloc's top first: a block allocated and freed at once merges back into
            // it, so the block below can then extend into it instead of moving.
            GROWING.store(true, Ordering::Relaxed);
            let extra = unsafe { dl.malloc(new_size - old, align) };
            if !extra.is_null() {
                unsafe { dl.free(extra, new_size - old, align) };
            }
            GROWING.store(false, Ordering::Relaxed);
        }
        unsafe { dl.realloc(ptr, old, align, new_size) }
    }
}

#[global_allocator]
static HEAP: Heap = Heap(RefCell::new(Dlmalloc::new_with_allocator(Pages)));
