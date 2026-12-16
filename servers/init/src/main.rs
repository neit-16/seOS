#![no_std]
#![no_main]

extern crate alloc;

mod console;
mod dtb;
mod heap;
mod kernel;
mod process;
#[cfg(feature = "selftest")]
mod proctest;
mod res;
#[cfg(feature = "selftest")]
mod selftest;
mod services;
mod sys;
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

// The root task's stack has no guard page: an overflow silently overwrites `init`'s statics
// (an earlier build lost its console that way). 128 KiB leaves room for the deepest path, a SPAWN
// from a program during the self-tests.
#[root_task(stack_size = 128 << 10)]
#[cfg_attr(feature = "panic-test", allow(unreachable_code, unused_variables))]
fn main(bootinfo: &sel4::BootInfoPtr) -> sel4::Result<Never> {
    #[cfg(feature = "selftest")]
    let t_start = counter();
    // Kernel printing is off (ui owns the UART): set up the allocator and the UART first.
    res::init(bootinfo);
    res::set_sched_control(bootinfo);
    let dtb = dtb::from_bootinfo(bootinfo);
    console::init(&dtb);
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
    log::info!("dtb: {}", dtb.root().model());

    #[cfg(feature = "selftest")]
    let tests_start = selftests_before_servers(bootinfo, &dtb, t_start);
    let mut pm = process::Processes::new(ram as u64);
    pm.start_servers(dtb::bytes(bootinfo))
        .expect("system servers");
    #[cfg(feature = "selftest")]
    selftests_with_servers(&mut pm, tests_start);

    // Test builds have login report when its first prompt is up (boot time).
    let leader_args: &[&str] = if cfg!(feature = "selftest") {
        &["--metrics"]
    } else {
        &[]
    };
    pm.start_leader(leader_args).expect("login");
    loop {
        pm.handle_next();
    }
}

/// Self-tests (`--features selftest`: `cargo xtask test`, `budget`, `bench`, `vbox-test`); a
/// normal boot goes straight to the shell. These need `init`'s IRQ control and run before the
/// servers start. Returns when the tests began.
#[cfg(feature = "selftest")]
fn selftests_before_servers(bootinfo: &sel4::BootInfoPtr, dtb: &fdt::Fdt, t_start: u64) -> u64 {
    let hz = counter_hz();
    let us = |ticks: u64| ticks * 1_000_000 / hz;
    let start = counter();
    selftest::run(dtb);
    services::check();
    let root = res::with(|r| r.owner(res::ROOT));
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
    crate::out!("METRIC init_ram_bytes={init_ram}");
    // The counter starts with the VM, so these include firmware, loader and kernel boot.
    crate::out!("METRIC boot_to_init_us={}", us(t_start));
    crate::out!("METRIC init_ready_us={}", us(counter()));
    selftest::irq_and_preemption(dtb);
    selftest::mcs_timer();
    start
}

/// The process tests, with `ui` and `devices` running.
#[cfg(feature = "selftest")]
fn selftests_with_servers(pm: &mut process::Processes, start: u64) {
    let us = |ticks: u64| ticks * 1_000_000 / counter_hz();
    // fs finishes starting (disk, mount, the shell's image) first, so it does not disturb the
    // measurements below.
    pm.wait_leader_image();
    // and `net`, which sysinit starts from fs's image meanwhile.
    pm.wait_net();
    // RAM after boot (budget 8 MB): measured with ui, devices and fs running.
    let free = res::with(|r| r.ram_free());
    crate::out!("METRIC ram_free_bytes={free}");
    proctest::run_all(pm);
    // init's free CSlots after the process tests (its CNode is fixed, `resource.md`).
    crate::out!("METRIC init_slots_free={}", res::with(|r| r.slots_free()));
    // Log bytes lost because ui could not keep up with init (expected: 0).
    crate::out!("METRIC log_dropped_bytes={}", console::dropped());
    // Time spent in self-tests: bench subtracts it from the shell's prompt time.
    crate::out!("METRIC selftest_us={}", us(counter() - start));
    crate::out!("INIT READY");
}
