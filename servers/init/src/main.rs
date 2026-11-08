#![no_std]
#![no_main]

mod console;
mod dtb;
mod heap;
mod kernel;
mod process;
mod proctest;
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
#[cfg_attr(feature = "panic-test", allow(unreachable_code, unused_variables))]
fn main(bootinfo: &sel4::BootInfoPtr) -> sel4::Result<Never> {
    let t_start = counter();
    // Kernel printing is off (ui owns the UART): set up the allocator and the UART first.
    res::init(bootinfo);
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
    selftest::run(&dtb);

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
    let us = |ticks: u64| ticks * 1_000_000 / hz;
    crate::out!("METRIC boot_to_init_us={}", us(t_start));
    crate::out!("METRIC init_ready_us={}", us(counter()));
    // Waits for RTC seconds, so it runs after the boot-time metrics.
    selftest::irq_and_preemption(&dtb);
    selftest::shared_timer();
    let mut pm = process::Processes::new();
    pm.start_servers(&dtb).expect("system servers");
    // RAM after boot (budget 8 MB): measured with ui and devices running.
    let free = res::with(|r| r.ram_free());
    crate::out!("METRIC ram_free_bytes={free}");
    proctest::run_all(&mut pm);
    // Log bytes lost because ui could not keep up with init (expected: 0).
    crate::out!("METRIC log_dropped_bytes={}", console::dropped());
    crate::out!("INIT READY");
    demo(&mut pm)
}

/// earlier and 03 demos: a crashing program is removed while the others keep running; then
/// the console: a program asks for a name, sleeps, tells the time; typed input is never lost;
/// a program starts three children and waits for them.
fn demo(pm: &mut process::Processes) -> ! {
    use process::Priority::{Background, Focus};
    let mut counter = 0;
    for name in ["hello", "counter", "spin", "crash"] {
        match pm.spawn(name, &[], None, Background) {
            Ok(pid) if name == "counter" => counter = pid,
            Ok(_) => {}
            Err(e) => log::error!("demo: spawn {name}: {e:?}"),
        }
    }
    pm.wait(counter);
    pm.kill_all();
    log::info!("demo: counter finished while spin ran; crash was removed");
    for name in ["echo", "typing", "parent"] {
        match pm.spawn(name, &[], None, Focus) {
            Ok(pid) => {
                pm.wait(pid);
            }
            Err(e) => log::error!("demo: spawn {name}: {e:?}"),
        }
    }
    log::info!("DEMO DONE");
    loop {
        pm.handle_next();
    }
}
