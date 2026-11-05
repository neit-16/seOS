#![no_std]
#![no_main]

use sel4::BootInfoExtraId;
use sel4_root_task::{Never, root_task};

fn tsc() -> u64 {
    // SAFETY: rdtsc only reads the timestamp counter; seL4 does not set CR4.TSD.
    unsafe { core::arch::x86_64::_rdtsc() }
}

#[root_task]
fn main(bootinfo: &sel4::BootInfoPtr) -> sel4::Result<Never> {
    let t_start = tsc();
    sel4::debug_println!("Hello from Rust root task");

    sel4::debug_println!("untyped:   #  paddr               bytes        kind");
    let (mut ram, mut device) = (0usize, 0usize);
    for (i, desc) in bootinfo.untyped_list().iter().enumerate() {
        let size = 1usize << desc.size_bits();
        let kind = if desc.is_device() { "device" } else { "ram" };
        if desc.is_device() {
            device += size;
        } else {
            ram += size;
        }
        sel4::debug_println!("        {i:4}  {:#018x}  {size:>11}  {kind}", desc.paddr());
    }
    sel4::debug_println!("ram untyped total: {} MiB", ram >> 20);
    sel4::debug_println!("device untyped total: {} MiB", device >> 20);
    sel4::debug_println!("empty cslots: {}", bootinfo.empty().range().len());

    let mut tsc_mhz = 0u64;
    for extra in bootinfo.extra() {
        let content = extra.content();
        if extra.id == BootInfoExtraId::X86TscFreq && content.len() >= 4 {
            tsc_mhz = u32::from_le_bytes(content[..4].try_into().unwrap()).into();
        }
        sel4::debug_println!("bootinfo extra: {:?} ({} bytes)", extra.id, content.len());
    }
    sel4::debug_println!("tsc frequency: {tsc_mhz} MHz");

    // Machine-readable lines for `cargo xtask budget` / `bench`.
    sel4::debug_println!("METRIC ram_free_bytes={ram}");
    // TSC counts from reset, so these include firmware, bootloader and kernel boot.
    if let (Some(start), Some(ready)) = (t_start.checked_div(tsc_mhz), tsc().checked_div(tsc_mhz)) {
        sel4::debug_println!("METRIC boot_to_init_us={start}");
        sel4::debug_println!("METRIC init_ready_us={ready}");
    }
    sel4::debug_println!("INIT READY");
    sel4::init_thread::suspend_self()
}
