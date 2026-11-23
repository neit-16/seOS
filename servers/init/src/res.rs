//! The root task's single resource allocator, plus IRQ handler caps.

use core::cell::RefCell;

use resource::{Allocator, Error, Meta, Owner, Slot};
use sel4::init_thread::slot::IRQ_CONTROL;

use crate::kernel::{Sel4, abs, err};

pub const ROOT: Owner = 0;
#[cfg(feature = "selftest")]
pub const TEST: Owner = 1;

/// Must match `KernelRootCNodeSizeBits` in kernel/config.cmake.
pub const CNODE_SLOTS: usize = 1 << 15;

// All-zero, so it lives in .bss rather than in the ELF image.
static mut META: [Meta; CNODE_SLOTS] = [Meta::ZEROED; CNODE_SLOTS];

struct Global(RefCell<Option<Allocator<'static, Sel4>>>);

// SAFETY: init is single-threaded.
unsafe impl Sync for Global {}

static RES: Global = Global(RefCell::new(None));

pub fn init(bootinfo: &sel4::BootInfo) {
    assert!(
        bootinfo.empty().end() <= CNODE_SLOTS,
        "root CNode larger than CNODE_SLOTS"
    );
    // SAFETY: init runs once, before anything else can reach META.
    let meta = unsafe { &mut *core::ptr::addr_of_mut!(META) };
    let mut a = Allocator::new(Sel4, meta);
    a.add_free_slots(bootinfo.empty().range());
    // Keep split pieces for reuse (fast) until a quarter of the CNode is left.
    a.set_merge_below(CNODE_SLOTS / 4);
    // ADR-39: programs never take the last 8 MiB, what the services may still take,
    // or the last 1,024 CSlots.
    a.set_reserve(crate::process::SYSTEM_RESERVE, CNODE_SLOTS / 16);
    let first = bootinfo.untyped().start();
    for (i, d) in bootinfo.untyped_list().iter().enumerate() {
        a.add_untyped(
            (first + i) as Slot,
            d.paddr() as u64,
            d.size_bits(),
            d.is_device(),
        );
    }
    *RES.0.borrow_mut() = Some(a);
}

/// Runs `f` with the allocator. `f` must not use the heap: the heap grows through this allocator,
/// so a heap allocation inside `f` panics with "already borrowed".
pub fn with<R>(f: impl FnOnce(&mut Allocator<'static, Sel4>) -> R) -> R {
    f(RES.0.borrow_mut().as_mut().expect("res::init not called"))
}

/// Deletes a cap made with `alloc_slot` (IRQ handlers) and frees its slot.
pub fn delete(slot: Slot) -> Result<(), Error> {
    abs(slot).delete().map_err(err)?;
    with(|r| r.free_slot(slot));
    Ok(())
}

#[cfg(feature = "selftest")]
fn issue(f: impl FnOnce(&sel4::AbsoluteCPtr) -> sel4::Result<()>) -> Result<Slot, Error> {
    let slot = with(|r| r.alloc_slot())?;
    f(&abs(slot)).map_err(|e| {
        with(|r| r.free_slot(slot));
        err(e)
    })?;
    Ok(slot)
}

/// IRQ handler cap for GIC interrupt `irq` (an SPI from the DTB). The kernel refuses an IRQ
/// that already has a handler cap.
#[cfg(feature = "selftest")]
pub fn irq(irq: usize, edge: bool) -> Result<Slot, Error> {
    issue(|dst| {
        IRQ_CONTROL
            .cap()
            .irq_control_get_trigger(irq as _, edge, dst)
    })
}

/// Registers `ntfn` to be signalled when `CNTVCT` reaches `deadline` (patch 5, ADR-17);
/// `u64::MAX` cancels. One shared deadline for the whole system: `devices` owns it.
pub fn set_timeout(deadline: u64, ntfn: Slot) -> Result<(), Error> {
    let irq_control = IRQ_CONTROL.cptr().bits();
    let ntfn = crate::kernel::cptr(ntfn).bits();
    match sel4::with_ipc_buffer_mut(|b| {
        usertimer::set_timeout(b.inner_mut(), irq_control, deadline, ntfn)
    }) {
        0 => Ok(()),
        code => Err(Error::Kernel(code as u32)),
    }
}
