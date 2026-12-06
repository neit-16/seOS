//! The root task's single resource allocator, plus IRQ handler caps.

use core::cell::RefCell;

use resource::{Allocator, Error, Meta, Owner, Slot};

#[cfg(feature = "selftest")]
use crate::kernel::abs;
use crate::kernel::{Sel4, err};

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
#[cfg(feature = "selftest")]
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
        sel4::init_thread::slot::IRQ_CONTROL
            .cap()
            .irq_control_get_trigger(irq as _, edge, dst)
    })
}

/// The kernel's `SchedControl` cap (one core), from bootinfo.
static SCHED_CONTROL: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// The µs to give the kernel for `us` real µs (ADR-47).
pub fn kernel_us(us: u64) -> u64 {
    usertimer::kernel_us(us, crate::counter_hz())
}

pub fn set_sched_control(bootinfo: &sel4::BootInfo) {
    let slot = bootinfo.sched_control().range().start;
    SCHED_CONTROL.store(slot, core::sync::atomic::Ordering::Relaxed);
}

pub fn sched_control() -> sel4::cap::SchedControl {
    crate::kernel::cap(SCHED_CONTROL.load(core::sync::atomic::Ordering::Relaxed) as Slot)
}

/// (Re)sets a scheduling context: `budget` µs of CPU every `period` µs (real time). Equal
/// budget and period: round-robin with a `budget` slice.
pub fn configure(sc: Slot, budget_us: u64, period_us: u64) -> Result<(), Error> {
    sched_control()
        .sched_control_configure_flags(
            crate::kernel::cap(sc),
            kernel_us(budget_us),
            kernel_us(period_us),
            0,
            0,
            0,
        )
        .map_err(err)
}

/// Gives `tcb` (of `owner`) a scheduling context of `budget_us` every `period_us` and
/// `priority`, and faults to `fault` (a cap in init's CSpace, copied into the TCB; `None`: none).
/// Returns the scheduling context.
pub fn schedule_in(
    r: &mut Allocator<'_, Sel4>,
    tcb: Slot,
    owner: Owner,
    priority: u8,
    budget_us: u64,
    period_us: u64,
    fault: Option<Slot>,
) -> Result<Slot, Error> {
    let size_bits = sel4::sys::seL4_MinSchedContextBits as usize;
    let sc = r.alloc(owner, sel4::ObjectBlueprint::SchedContext { size_bits })?;
    configure(sc, budget_us, period_us)?;
    let fault = fault.map_or(sel4::init_thread::slot::NULL.cptr(), crate::kernel::cptr);
    crate::kernel::cap::<sel4::cap_type::Tcb>(tcb)
        .tcb_set_sched_params(
            sel4::init_thread::slot::TCB.cap(),
            0,
            priority as sel4::Word,
            crate::kernel::cap(sc),
            fault.cast(),
        )
        .map_err(err)?;
    Ok(sc)
}

/// `schedule_in`, taking the allocator.
#[cfg(feature = "selftest")]
pub fn schedule(
    tcb: Slot,
    owner: Owner,
    priority: u8,
    budget_us: u64,
    period_us: u64,
    fault: Option<Slot>,
) -> Result<Slot, Error> {
    with(|r| schedule_in(r, tcb, owner, priority, budget_us, period_us, fault))
}
