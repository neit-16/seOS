//! The root task's single resource allocator, plus IRQ handler caps.

mod label {
    include!(concat!(env!("OUT_DIR"), "/label.rs"));
}

use core::cell::RefCell;

use resource::{Allocator, Error, Meta, Owner, Slot};
use sel4::init_thread::slot::IRQ_CONTROL;

use crate::kernel::{Sel4, abs, err};

pub const ROOT: Owner = 0;
pub const TEST: Owner = 1;

/// Must match `KernelRootCNodeSizeBits` in kernel/config.cmake.
pub const CNODE_SLOTS: usize = 1 << 14;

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
    use crate::kernel::cptr;
    let info = sel4::MessageInfo::new(label::SET_TIMEOUT, 0, 1, 1);
    let out = sel4::with_ipc_buffer_mut(|b| {
        let raw = b.inner_mut();
        raw.msg[0] = deadline;
        raw.caps_or_badges[0] = cptr(ntfn).bits();
        raw.seL4_Call(IRQ_CONTROL.cptr().bits(), info.into_inner())
    });
    match sel4::MessageInfo::from_inner(out).label() {
        0 => Ok(()),
        code => Err(Error::Kernel(code as u32)),
    }
}
