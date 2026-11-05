#![no_std]
#![no_main]

mod dtb;
mod heap;
mod kernel;
mod logger;
mod res;
mod selftest;
mod vspace;

use sel4_root_task::{Never, root_task};

/// The virtual counter (`KernelArmExportVCNTUser`): ticks since the VM started.
fn counter() -> u64 {
    let ticks: u64;
    // SAFETY: reads a counter register; the kernel lets EL0 read it.
    unsafe { core::arch::asm!("mrs {}, cntvct_el0", out(reg) ticks) };
    ticks
}

fn counter_hz() -> u64 {
    let hz: u64;
    // SAFETY: CNTFRQ_EL0 is readable from EL0 whenever the counter is.
    unsafe { core::arch::asm!("mrs {}, cntfrq_el0", out(reg) hz) };
    hz
}

#[root_task]
fn main(bootinfo: &sel4::BootInfoPtr) -> sel4::Result<Never> {
    let t_start = counter();
    logger::init();
    log::info!("Hello from Rust root task");
    #[cfg(feature = "panic-test")]
    panic!("panic-test requested");

    let (mut ram, mut device) = (0usize, 0usize);
    for desc in bootinfo.untyped_list() {
        if desc.is_device() {
            device += 1;
        } else {
            ram += 1 << desc.size_bits();
        }
    }
    log::info!(
        "untyped: {} MiB ram, {device} device regions; {} empty cslots",
        ram >> 20,
        bootinfo.empty().range().len()
    );
    for extra in bootinfo.extra() {
        log::info!(
            "bootinfo extra: {:?} ({} bytes)",
            extra.id,
            extra.content().len()
        );
    }
    let hz = counter_hz();
    log::info!("counter: {} kHz", hz / 1000);
    let dtb = dtb::from_bootinfo(bootinfo);
    log::info!("dtb: {}", dtb.root().model());

    res::init(bootinfo);
    selftest::run(&dtb);

    let (free, root) = res::with(|r| (r.ram_free(), r.owner(res::ROOT)));
    // Boot image (code, data, .bss incl. allocator metadata) + root CNode + what init allocated.
    let image = bootinfo.user_image_frames().len() * 4096;
    let init_ram = image + res::CNODE_SLOTS * 32 + root.used as usize;
    log::info!(
        "init: {} KiB image, {} KiB allocated, heap {} KiB",
        image >> 10,
        root.used >> 10,
        heap::mapped() >> 10
    );

    // Machine-readable lines for `cargo xtask budget` / `bench`.
    sel4::debug_println!("METRIC ram_free_bytes={free}");
    sel4::debug_println!("METRIC init_ram_bytes={init_ram}");
    // The counter starts with the VM, so these include firmware, loader and kernel boot.
    let us = |ticks: u64| ticks * 1_000_000 / hz;
    sel4::debug_println!("METRIC boot_to_init_us={}", us(t_start));
    sel4::debug_println!("METRIC init_ready_us={}", us(counter()));
    sel4::debug_println!("INIT READY");
    sel4::init_thread::suspend_self()
}
