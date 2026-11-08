//! Program heap: dlmalloc over pages `init` maps on `GROW`, charged to the program's pool
//!. When the pool is empty, allocation fails (`try_reserve` reports it; plain
//! allocations abort through the panic handler).

use core::alloc::{GlobalAlloc, Layout};
use core::cell::RefCell;
use core::ptr;

use dlmalloc::Dlmalloc;

struct Pages;

// SAFETY: hands out fresh, zeroed, mapped memory from init that is never returned twice.
unsafe impl dlmalloc::Allocator for Pages {
    fn alloc(&self, size: usize) -> (*mut u8, usize, u32) {
        let size = size.next_multiple_of(abi::PAGE);
        match crate::grow(size) {
            Ok(p) => (p, size, 0),
            Err(_) => (ptr::null_mut(), 0, 0),
        }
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
}

#[global_allocator]
static HEAP: Heap = Heap(RefCell::new(Dlmalloc::new_with_allocator(Pages)));
