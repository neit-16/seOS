//! Program heap: dlmalloc over pages `init` maps on `GROW`, charged to the program's pool
//!. When the pool is empty, allocation fails (`try_reserve` reports it; plain
//! allocations abort through the panic handler).

use core::alloc::{GlobalAlloc, Layout};
use core::cell::RefCell;
use core::ptr;
use core::sync::atomic::{AtomicUsize, Ordering};

use dlmalloc::Dlmalloc;

struct Pages;

/// `init` maps whole 2 MiB pieces of a `GROW` with one large page each.
const LARGE: usize = 2 << 20;
/// End of the heap so far (an atomic only to be a safe static: programs are single-threaded).
static BRK: AtomicUsize = AtomicUsize::new(abi::HEAP_BASE);

// SAFETY: hands out fresh, zeroed, mapped memory from init that is never returned twice.
unsafe impl dlmalloc::Allocator for Pages {
    fn alloc(&self, size: usize) -> (*mut u8, usize, u32) {
        let size = size.next_multiple_of(abi::PAGE);
        // Past its first 2 MiB the heap grows in whole 2 MiB pieces: `init` starts those on a
        // 2 MiB boundary, so they stay contiguous (dlmalloc extends its top in place) and cost
        // one CSlot each. Exactly `size` when the pool cannot give the rounded amount.
        let rounded = if BRK.load(Ordering::Relaxed) - abi::HEAP_BASE >= LARGE {
            size.next_multiple_of(LARGE)
        } else {
            size
        };
        for len in [rounded, size] {
            if let Ok(p) = crate::grow(len) {
                BRK.store(p as usize + len, Ordering::Relaxed);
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

    // shortcut: memory is never given back to init before the program exits; add a SHRINK
    // request if long-running programs need it.
    fn free_part(&self, _ptr: *mut u8, _old: usize, _new: usize) -> bool {
        false
    }

    fn free(&self, _ptr: *mut u8, _size: usize) -> bool {
        false
    }

    fn can_release_part(&self, _flags: u32) -> bool {
        false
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
            let extra = unsafe { dl.malloc(new_size - old, align) };
            if !extra.is_null() {
                unsafe { dl.free(extra, new_size - old, align) };
            }
        }
        unsafe { dl.realloc(ptr, old, align, new_size) }
    }
}

#[global_allocator]
static HEAP: Heap = Heap(RefCell::new(Dlmalloc::new_with_allocator(Pages)));
