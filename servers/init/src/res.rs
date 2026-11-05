//! The root task's single resource allocator, plus x86 I/O port and IRQ caps.

use core::cell::RefCell;

use resource::{Allocator, Error, Meta, Owner, Slot};
use sel4::init_thread::slot::{IO_PORT_CONTROL, IRQ_CONTROL};

use crate::kernel::{Sel4, abs, cptr, err};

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

/// Deletes a cap made with `alloc_slot` (I/O ports, IRQ handlers) and frees its slot.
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

/// A cap for the I/O ports `first..=last`. The kernel refuses ranges that overlap one already issued.
pub struct IoPort {
    pub slot: Slot,
}

pub fn ioport(first: u16, last: u16) -> Result<IoPort, Error> {
    let slot = issue(|dst| {
        IO_PORT_CONTROL
            .cap()
            .ioport_control_issue(first.into(), last.into(), dst)
    })?;
    Ok(IoPort { slot })
}

macro_rules! port_io {
    ($($read:ident $write:ident $ty:ty, $in:ident $out:ident;)*) => {
        #[allow(dead_code)] // 16-bit access is for drivers on
        impl IoPort {
            $(
                pub fn $read(&self, port: u16) -> Result<$ty, Error> {
                    let bits = cptr(self.slot).bits();
                    let r = sel4::with_ipc_buffer_mut(|b| b.inner_mut().$in(bits, port));
                    check(r.error).map(|()| r.result)
                }

                pub fn $write(&self, port: u16, value: $ty) -> Result<(), Error> {
                    let bits = cptr(self.slot).bits();
                    check(sel4::with_ipc_buffer_mut(|b| b.inner_mut().$out(bits, port.into(), value.into())))
                }
            )*
        }
    };
}

port_io! {
    in8 out8 u8, seL4_X86_IOPort_In8 seL4_X86_IOPort_Out8;
    in16 out16 u16, seL4_X86_IOPort_In16 seL4_X86_IOPort_Out16;
    in32 out32 u32, seL4_X86_IOPort_In32 seL4_X86_IOPort_Out32;
}

fn check(code: sel4::sys::seL4_Error::Type) -> Result<(), Error> {
    match sel4::Error::from_sys(code) {
        None => Ok(()),
        Some(e) => Err(err(e)),
    }
}

/// IRQ handler cap for an IOAPIC pin (ISA devices). `level`/`polarity` as in `seL4_IRQControl_GetIOAPIC`.
pub fn irq_ioapic(
    ioapic: usize,
    pin: usize,
    level: bool,
    low: bool,
    vector: usize,
) -> Result<Slot, Error> {
    let (level, low) = (level as sel4::Word, low as sel4::Word);
    issue(|dst| {
        IRQ_CONTROL.cap().irq_control_get_ioapic(
            ioapic as _,
            pin as _,
            level,
            low,
            vector as _,
            dst,
        )
    })
}

/// IRQ handler cap for an MSI of PCI device `bus:dev.func`.
pub fn irq_msi(
    bus: usize,
    dev: usize,
    func: usize,
    handle: usize,
    vector: usize,
) -> Result<Slot, Error> {
    issue(|dst| {
        IRQ_CONTROL.cap().irq_control_get_msi(
            bus as _,
            dev as _,
            func as _,
            handle as _,
            vector as _,
            dst,
        )
    })
}
