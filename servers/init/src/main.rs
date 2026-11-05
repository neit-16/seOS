#![no_std]
#![no_main]

mod heap;
mod kernel;
mod logger;
mod res;
mod selftest;
mod vspace;

use sel4::BootInfoExtraId;
use sel4_root_task::{Never, root_task};

fn tsc() -> u64 {
    // SAFETY: rdtsc only reads the timestamp counter; seL4 does not set CR4.TSD.
    unsafe { core::arch::x86_64::_rdtsc() }
}

#[root_task]
fn main(bootinfo: &sel4::BootInfoPtr) -> sel4::Result<Never> {
    let t_start = tsc();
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
    let mut tsc_mhz = 0u64;
    for extra in bootinfo.extra() {
        let content = extra.content();
        if extra.id == BootInfoExtraId::X86TscFreq && content.len() >= 4 {
            tsc_mhz = u32::from_le_bytes(content[..4].try_into().unwrap()).into();
        }
        log::info!("bootinfo extra: {:?} ({} bytes)", extra.id, content.len());
    }

    res::init(bootinfo);
    selftest::run();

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
    // TSC counts from reset, so these include firmware, bootloader and kernel boot.
    if let (Some(start), Some(ready)) = (t_start.checked_div(tsc_mhz), tsc().checked_div(tsc_mhz)) {
        sel4::debug_println!("METRIC boot_to_init_us={start}");
        sel4::debug_println!("METRIC init_ready_us={ready}");
    }
    sel4::debug_println!("INIT READY");
    sel4::init_thread::suspend_self()
}
