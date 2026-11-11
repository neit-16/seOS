//! `init`'s heap: dlmalloc over frames mapped on demand into a reserved address range.
//! Memory dlmalloc trims or frees is unmapped and its frames returned to the allocator.

use core::alloc::{GlobalAlloc, Layout};
use core::cell::{Cell, RefCell};
use core::ptr;

use dlmalloc::Dlmalloc;
use resource::Slot;
use sel4::FrameObjectType;
use sel4::init_thread::slot::VSPACE;

use crate::res::{self, ROOT};
use crate::vspace::{self, Rights};

const BASE: usize = 0x10_0000_0000;
const MAX: usize = 64 << 20;
const FIRST: usize = 256 << 10;
const PAGE: usize = 4096;

struct Frames {
    /// Bytes mapped above `BASE`.
    top: Cell<usize>,
}

/// Frame cap of each mapped heap page, indexed by page number from `BASE`. Kept out of `HEAP`,
/// whose dlmalloc state is not all-zero, so this table stays in .bss instead of the ELF file.
struct Slots(RefCell<[Slot; MAX / PAGE]>);

// SAFETY: init is single-threaded.
unsafe impl Sync for Slots {}

static SLOTS: Slots = Slots(RefCell::new([0; MAX / PAGE]));

// SAFETY: only reached through `Heap`, which init's single thread owns.
unsafe impl Send for Frames {}

impl Frames {
    fn map_page(&self, vaddr: usize) -> Result<(), resource::Error> {
        let slot = res::with(|r| {
            let f = r.alloc(ROOT, FrameObjectType::GRANULE.blueprint())?;
            match vspace::map(r, ROOT, VSPACE.cap(), f, vaddr, Rights::RW) {
                Ok(()) => Ok(f),
                Err(e) => r.free(f).and(Err(e)),
            }
        })?;
        SLOTS.0.borrow_mut()[(vaddr - BASE) / PAGE] = slot;
        Ok(())
    }

    /// Frees the frames of `vaddr..vaddr+len`; deleting a frame cap also unmaps it.
    fn release(&self, vaddr: usize, len: usize) {
        for page in (vaddr..vaddr + len).step_by(PAGE) {
            let slot = SLOTS.0.borrow()[(page - BASE) / PAGE];
            res::with(|r| r.free(slot)).expect("free heap frame");
        }
    }
}

// SAFETY: returns page-aligned, zeroed, mapped memory that is never handed out twice.
unsafe impl dlmalloc::Allocator for Frames {
    fn alloc(&self, size: usize) -> (*mut u8, usize, u32) {
        let base = BASE + self.top.get();
        let floor = if base == BASE { FIRST } else { PAGE };
        let size = size.max(floor).next_multiple_of(PAGE);
        if base + size > BASE + MAX {
            return (ptr::null_mut(), 0, 0);
        }
        for page in (base..base + size).step_by(PAGE) {
            if let Err(e) = self.map_page(page) {
                log::warn!("heap could not grow by {size} bytes: {e:?}");
                self.release(base, page - base);
                return (ptr::null_mut(), 0, 0);
            }
        }
        self.top.set(base + size - BASE);
        (base as *mut u8, size, 0)
    }

    fn remap(&self, _ptr: *mut u8, _old: usize, _new: usize, _can_move: bool) -> *mut u8 {
        ptr::null_mut()
    }

    /// dlmalloc trims the free tail of a segment (above its 2 MiB trim threshold) through here.
    fn free_part(&self, ptr: *mut u8, old: usize, new: usize) -> bool {
        self.free((ptr as usize + new) as *mut u8, old - new)
    }

    fn free(&self, ptr: *mut u8, size: usize) -> bool {
        let vaddr = ptr as usize;
        self.release(vaddr, size);
        // shortcut: address space is reused only when the freed block is the topmost one;
        // holes below stay unused. Fine for init's 64 MiB reservation; add a free list if it fills.
        if vaddr + size == BASE + self.top.get() {
            self.top.set(vaddr - BASE);
        }
        true
    }

    fn can_release_part(&self, _flags: u32) -> bool {
        true
    }

    fn allocates_zeros(&self) -> bool {
        true // seL4 zeroes memory on retype
    }

    fn page_size(&self) -> usize {
        PAGE
    }
}

struct Heap(RefCell<Dlmalloc<Frames>>);

// SAFETY: init is single-threaded.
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
static HEAP: Heap = Heap(RefCell::new(Dlmalloc::new_with_allocator(Frames {
    top: Cell::new(0),
})));

/// Bytes of address space mapped for the heap so far.
#[cfg(feature = "selftest")]
pub fn mapped() -> usize {
    HEAP.0.borrow().allocator().top.get()
}
