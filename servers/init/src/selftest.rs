//! Boot-time self-test of the resource layer. Panics on the first failure.

extern crate alloc;

use alloc::vec::Vec;

use resource::{Error, Slot};
use sel4::{FrameObjectType, ObjectBlueprint, TranslationTableObjectType};

use crate::kernel::cap;
use crate::res::{self, TEST};
use crate::vspace::{self, PageSize, Rights};

const MIB: usize = 1 << 20;

pub fn run() {
    let start = res::with(|r| r.ram_free());
    churn();
    out_of_memory();
    map_and_touch(0x20_0000_0000, 64 * MIB, PageSize::Large);
    map_and_touch(0x30_0000_0000, 4 * MIB, PageSize::Small);
    frame_paddr();
    ioports_and_irqs();
    let end = res::with(|r| r.ram_free());
    assert_eq!(start, end, "self-test leaked {} bytes", start - end);
    heap();
    log::info!("RESOURCE SELFTEST: PASS");
}

/// 10,000 create/destroy rounds of every object kind must give back every byte.
fn churn() {
    let kinds = [
        ObjectBlueprint::Tcb,
        ObjectBlueprint::Endpoint,
        ObjectBlueprint::Notification,
        ObjectBlueprint::CNode { size_bits: 4 },
        FrameObjectType::_4k.blueprint(),
        TranslationTableObjectType::PageTable.blueprint(),
    ];
    let before = res::with(|r| r.ram_free());
    for _ in 0..10_000 {
        res::with(|r| {
            let mut slots = [0 as Slot; 6];
            for (slot, kind) in slots.iter_mut().zip(kinds) {
                *slot = r.alloc(TEST, kind).expect("alloc");
            }
            for slot in slots {
                r.free(slot).expect("free");
            }
        });
    }
    let after = res::with(|r| r.ram_free());
    assert_eq!(before, after, "churn leaked memory");
    log::info!(
        "churn: 10000 rounds x 6 objects, ram free unchanged ({} MiB)",
        after as usize / MIB
    );
}

/// A pool limit and real exhaustion both come back as `OutOfMemory`, never a panic.
fn out_of_memory() {
    let frame = FrameObjectType::_4k.blueprint();
    res::with(|r| {
        r.set_limit(TEST, 64 << 10);
        let mut n = 0;
        let e = loop {
            match r.alloc(TEST, frame) {
                Ok(_) => n += 1,
                Err(e) => break e,
            }
        };
        assert_eq!(
            (n, e),
            (16, Error::OutOfMemory),
            "64 KiB pool must hold 16 frames"
        );
        r.free_owner(TEST).expect("free_owner");
        r.set_limit(TEST, u64::MAX);
    });
    log::info!("pool limit: 16 frames then OutOfMemory");
}

/// Maps `len` bytes, writes and reads back every word, then frees it all.
fn map_and_touch(vaddr: usize, len: usize, size: PageSize) {
    res::with(|r| vspace::map_ram(r, TEST, vaddr, len, size, Rights::RW)).expect("map_ram");
    // SAFETY: `vaddr..vaddr+len` was just mapped read-write and nothing else uses it.
    let words = unsafe { core::slice::from_raw_parts_mut(vaddr as *mut u64, len / 8) };
    for (i, w) in words.iter_mut().enumerate() {
        *w = i as u64 ^ 0x5a5a_5a5a_5a5a_5a5a;
    }
    let bad = words
        .iter()
        .enumerate()
        .filter(|&(i, &w)| w != i as u64 ^ 0x5a5a_5a5a_5a5a_5a5a)
        .count();
    assert_eq!(bad, 0, "{bad} words read back wrong");
    let (objects, used) = res::with(|r| (r.owner(TEST).objects, r.owner(TEST).used));
    res::with(|r| r.free_owner(TEST)).expect("free_owner");
    log::info!(
        "mapped {} MiB with {size:?} pages ({objects} objects, {} KiB incl. page tables), verified, freed",
        len / MIB,
        used / 1024
    );
}

/// The allocator's physical address for a frame matches the kernel's, for RAM and for a device
/// frame requested at a fixed address (the VGA text buffer, present on QEMU and VirtualBox).
fn frame_paddr() {
    const VGA: u64 = 0xb8000;
    let frame = FrameObjectType::_4k.blueprint();
    let ram_before = res::with(|r| r.ram_free());
    for device in [false, true] {
        let slot = res::with(|r| {
            if device {
                r.alloc_device(TEST, frame, VGA)
            } else {
                r.alloc(TEST, frame)
            }
        })
        .expect("alloc frame");
        let kernel = cap::<sel4::cap_type::Granule>(slot)
            .frame_get_address()
            .expect("get address");
        let ours = res::with(|r| r.paddr(slot)).expect("paddr");
        assert_eq!(kernel as u64, ours);
        if device {
            assert_eq!(ours, VGA);
        }
        res::with(|r| r.free(slot)).expect("free");
    }
    assert_eq!(res::with(|r| r.ram_free()), ram_before);
    log::info!("frame paddr matches kernel (RAM and device frame at {VGA:#x})");
}

fn ioports_and_irqs() {
    const COM1: u16 = 0x3f8;
    const SCRATCH: u16 = COM1 + 7;
    let port = res::ioport(COM1, COM1 + 7).expect("COM1 ports");
    port.out8(SCRATCH, 0xa5).expect("write scratch");
    assert_eq!(
        port.in8(SCRATCH),
        Ok(0xa5),
        "UART scratch register must read back"
    );
    assert!(
        res::ioport(COM1, COM1).is_err(),
        "overlapping range must be refused"
    );
    assert!(
        port.in8(0x60).is_err(),
        "port outside the cap must be refused"
    );

    // 32-bit access: vendor ID of PCI host bridge 00:00.0 through config mechanism #1.
    let pci = res::ioport(0xcf8, 0xcff).expect("PCI config ports");
    pci.out32(0xcf8, 0x8000_0000).expect("select 00:00.0");
    let id = pci.in32(0xcfc).expect("read vendor/device");
    assert_ne!(id & 0xffff, 0xffff, "no PCI host bridge answered");

    let ioapic = res::irq_ioapic(0, 4, false, false, 4).expect("IOAPIC IRQ");
    let msi = res::irq_msi(0, 3, 0, 0, 20).expect("MSI IRQ");
    for slot in [port.slot, pci.slot, ioapic, msi] {
        res::delete(slot).expect("delete");
    }
    log::info!(
        "io ports: 8/32-bit ok, PCI 00:00.0 id {id:#010x}, overlap refused; IOAPIC and MSI IRQ caps ok"
    );
}

/// The heap maps 256 KiB on first use, grows on demand and gives large blocks back.
fn heap() {
    let first = alloc::boxed::Box::new(1u8);
    let initial = crate::heap::mapped();
    assert_eq!(initial, 256 << 10);
    let free_before = res::with(|r| r.ram_free());
    let v: Vec<u32> = (0..1_000_000).collect();
    assert_eq!(v.iter().map(|&x| x as u64).sum::<u64>(), 499_999_500_000);
    let grown = crate::heap::mapped();
    drop(v);
    drop(first);
    // Only page tables created for the grown range may stay behind.
    let free_after = res::with(|r| r.ram_free());
    assert!(
        free_after + (64 << 10) >= free_before,
        "heap kept {} bytes",
        free_before - free_after
    );
    log::info!(
        "heap: {} KiB at first use, {} KiB with a 1M-element Vec, {} KiB after dropping it",
        initial / 1024,
        grown / 1024,
        crate::heap::mapped() / 1024
    );
}
