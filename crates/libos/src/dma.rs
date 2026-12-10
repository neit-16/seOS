//! ADR-58: the caches around DMA, for drivers and `dmaguard`.
//!
//! On a machine whose devices do not snoop the CPU's caches, a device reads memory, not what
//! the CPU left in its cache, and the CPU may read stale lines after a device wrote. So:
//! - [`to_device`] before a device reads what the CPU wrote (queues, descriptors, data to send
//!   or to write): the lines are cleaned (written back);
//! - [`from_device`] before a device writes memory (so no dirty line is written over its data
//!   later) and again before the CPU reads what it wrote: the lines are cleaned and invalidated.
//!
//! Through seL4 (`seL4_ARM_VSpace_Clean_Data`, `..._CleanInvalidate_Data`) on the process's own
//! VSpace (`abi::CAP_VSPACE_SELF`), one call per page: the kernel refuses a range across pages,
//! and user mode may not run the instructions under every kernel build (not with hypervisor
//! support, the assured build). QEMU's and VirtualBox's devices snoop: there the calls cost
//! time and change nothing, so they are skipped when the device tree says so ([`configure`]).

use core::sync::atomic::{AtomicBool, Ordering};

const PAGE: usize = 4096;

/// The argument `sysinit` adds for drivers and `dmaguard` when the PCIe host bridge is
/// `dma-coherent` and the build is not a test build.
pub const COHERENT_ARG: &str = "dma-coherent";

static COHERENT: AtomicBool = AtomicBool::new(false);

/// At a driver's start: with [`COHERENT_ARG`], [`to_device`] and [`from_device`] do nothing.
pub fn configure(args: &crate::Args) {
    if args.iter().any(|a| a == COHERENT_ARG) {
        COHERENT.store(true, Ordering::Relaxed);
    }
}

fn ipc() -> &'static mut sel4_sys::seL4_IPCBuffer {
    // SAFETY: init maps the IPC buffer there; drivers and `dmaguard` are single-threaded.
    unsafe { &mut *(abi::IPC_BUFFER as *mut sel4_sys::seL4_IPCBuffer) }
}

/// `op` on `[va, va + len)`, a page at a time. A failure is a bug (no cap, a range not mapped
/// here): panics, so that it shows in the tests rather than as stale data on hardware.
fn each_page(va: usize, len: usize, clean_only: bool) {
    if COHERENT.load(Ordering::Relaxed) {
        return;
    }
    let cap = abi::CAP_VSPACE_SELF as sel4_sys::seL4_CPtr;
    let end = va + len;
    let mut at = va;
    while at < end {
        let to = ((at & !(PAGE - 1)) + PAGE).min(end);
        let e = if clean_only {
            ipc().seL4_ARM_VSpace_Clean_Data(cap, at as u64, to as u64)
        } else {
            ipc().seL4_ARM_VSpace_CleanInvalidate_Data(cap, at as u64, to as u64)
        };
        assert!(
            e == 0,
            "dma: cache operation on {at:#x}..{to:#x}: seL4 error {e}"
        );
        at = to;
    }
}

/// Before a device reads `[va, va + len)`: what the CPU wrote reaches memory.
pub fn to_device(va: usize, len: usize) {
    each_page(va, len, true);
}

/// Before a device writes `[va, va + len)`, and before the CPU reads what it wrote: no line of
/// it stays in the cache, dirty or stale.
pub fn from_device(va: usize, len: usize) {
    each_page(va, len, false);
}
