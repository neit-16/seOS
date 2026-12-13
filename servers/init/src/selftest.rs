//! Boot-time self-test of the resource layer. Panics on the first failure.

extern crate alloc;

use alloc::vec::Vec;
use core::ptr;
use core::sync::atomic::{AtomicU64, Ordering};

use resource::{Error, Slot};
use sel4::{FrameObjectType, ObjectBlueprint, TranslationTableObjectType};

use crate::dtb;
use crate::kernel::cap;
use crate::res::{self, TEST};
use crate::vspace::{self, PageSize, Rights};

const MIB: usize = 1 << 20;

pub fn run(dtb: &fdt::Fdt) {
    let start = res::with(|r| r.ram_free());
    churn();
    out_of_memory();
    map_and_touch(0x20_0000_0000, 64 * MIB, PageSize::Large);
    map_and_touch(0x30_0000_0000, 4 * MIB, PageSize::Small);
    // PL031 RTC: present on QEMU virt and VirtualBox ARM, and not claimed by the kernel (the
    // PL011 is, while kernel printing is on).
    let rtc = dtb::device(dtb, "arm,pl031").expect("no PL031 in DTB");
    frame_paddr(rtc.paddr);
    mmio_and_irq(&rtc);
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
        FrameObjectType::GRANULE.blueprint(),
        TranslationTableObjectType::PT.blueprint(),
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
    let frame = FrameObjectType::GRANULE.blueprint();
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
/// frame requested at a fixed address.
fn frame_paddr(device_paddr: u64) {
    let frame = FrameObjectType::GRANULE.blueprint();
    let ram_before = res::with(|r| r.ram_free());
    for device in [false, true] {
        let slot = res::with(|r| {
            if device {
                r.alloc_device(TEST, frame, device_paddr)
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
            assert_eq!(ours, device_paddr);
        }
        res::with(|r| r.free(slot)).expect("free");
    }
    assert_eq!(res::with(|r| r.ram_free()), ram_before);
    log::info!("frame paddr matches kernel (RAM and device frame at {device_paddr:#x})");
}

/// Maps the RTC's registers uncached, checks its PrimeCell ID, and takes its IRQ (only once).
fn mmio_and_irq(rtc: &dtb::Device) {
    const VADDR: usize = 0x40_0000_0000;
    let frame = FrameObjectType::GRANULE.blueprint();
    let vspace = sel4::init_thread::slot::VSPACE.cap();
    res::with(|r| {
        let slot = r.alloc_device(TEST, frame, rtc.paddr)?;
        vspace::map(r, TEST, vspace, slot, VADDR, Rights::Device)
    })
    .expect("map RTC");
    // SAFETY: VADDR maps the RTC's 4 KiB register frame; reads have no side effects.
    let reg = |off: usize| unsafe { core::ptr::read_volatile((VADDR + off) as *const u32) } & 0xff;
    let periph = [0xfe0, 0xfe4].map(reg);
    let cell = [0xff0, 0xff4, 0xff8, 0xffc].map(reg);
    assert_eq!(periph, [0x31, 0x10], "PL031 peripheral ID");
    assert_eq!(cell, [0x0d, 0xf0, 0x05, 0xb1], "PrimeCell ID");
    // SAFETY: as above; RTCDR is the current time in seconds.
    let now = unsafe { core::ptr::read_volatile(VADDR as *const u32) };

    let spi = rtc.irq.expect("PL031 without interrupt");
    let irq = res::irq(spi, false).expect("IRQ cap");
    assert!(
        res::irq(spi, false).is_err(),
        "second cap for one IRQ must be refused"
    );
    res::delete(irq).expect("delete");
    res::with(|r| r.free_owner(TEST)).expect("free_owner");
    log::info!(
        "mmio: PL031 at {:#x} id ok, RTC {now} s; IRQ {spi} cap ok, duplicate refused",
        rtc.paddr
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

/// Progress counters of the two preemption-test threads.
static SPINS: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
/// Counter value when each thread first ran: the gap is one time slice.
static FIRST_RUN: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// Never blocks: it can only see the other thread's counter move if the kernel timer preempts it.
extern "C" fn spinner(me: usize, done: usize) -> ! {
    FIRST_RUN[me].store(crate::counter(), Ordering::Relaxed);
    loop {
        SPINS[me].fetch_add(1, Ordering::Relaxed);
        if SPINS[1 - me].load(Ordering::Relaxed) > 0 {
            // No IPC buffer or TLS here: a register-only send, which signals a notification.
            let info = sel4::sys::seL4_MessageInfo::new(0, 0, 0, 0);
            sel4::sys::seL4_SendWithMRsWithoutIPCBuffer(done as _, info, None, None, None, None);
            loop {
                core::hint::spin_loop();
            }
        }
    }
}

/// a device IRQ reaches user level and is acked three times (GICv3 EOImode 0 on the
/// patched kernel, ADR-17), and the kernel timer preempts threads that never block.
pub fn irq_and_preemption(dtb: &fdt::Fdt) {
    const RTC: usize = 0x40_0000_0000;
    const STACKS: usize = 0x50_0000_0000;
    const STACK: usize = 16 << 10;
    // PL031 registers.
    const DR: usize = 0x00;
    const MR: usize = 0x04;
    const CR: usize = 0x0c;
    const IMSC: usize = 0x10;
    const RIS: usize = 0x14;
    const MIS: usize = 0x18;
    const ICR: usize = 0x1c;

    let rtc = dtb::device(dtb, "arm,pl031").expect("no PL031 in DTB");
    let vspace = sel4::init_thread::slot::VSPACE.cap();
    // The interrupt signals badge 1, so that a poll tells it from nothing.
    let (ntfn, badged) = res::with(|r| -> Result<(Slot, Slot), Error> {
        let frame = r.alloc_device(TEST, FrameObjectType::GRANULE.blueprint(), rtc.paddr)?;
        vspace::map(r, TEST, vspace, frame, RTC, Rights::Device)?;
        let ntfn = r.alloc(TEST, ObjectBlueprint::Notification)?;
        let badged = r.alloc_copy(TEST)?;
        caps::abs(badged)
            .mint(&caps::abs(ntfn), sel4::CapRights::all(), 1)
            .expect("badged RTC notification");
        Ok((ntfn, badged))
    })
    .expect("RTC mapping and notification");
    let ntfn = cap::<sel4::cap_type::Notification>(ntfn);
    let irq = res::irq(rtc.irq.expect("PL031 without interrupt"), false).expect("RTC IRQ");
    let handler = cap::<sel4::cap_type::IrqHandler>(irq);
    handler
        .irq_handler_set_notification(cap(badged))
        .expect("bind IRQ");
    // SAFETY: RTC maps the PL031's registers (uncached); nothing else uses them.
    let write = |off: usize, v: u32| unsafe { ptr::write_volatile((RTC + off) as *mut u32, v) };
    let read = |off: usize| unsafe { ptr::read_volatile((RTC + off) as *const u32) };
    write(CR, 1);
    // QEMU's PL031 keeps its state across a machine reset (it has no reset). After a
    // watchdog reset its line may have been up before this handler existed, and the kernel then
    // masked the IRQ: drop the line (either IMSC value, as `devices` does), then acknowledge
    // once so that the IRQ is unmasked.
    write(IMSC, 0);
    write(ICR, 1);
    if read(MIS) != 0 {
        write(IMSC, 1);
    }
    if read(MIS) == 0 {
        handler.irq_handler_ack().expect("ack IRQ");
    }
    // VirtualBox's PL031 inverts IMSC (1 masks) and ignores RTCICR, so its interrupt stays
    // latched after the first match. Wait for the match, then pick the IMSC value that makes the
    // line active: each round is still one full deliver/mask/ack/unmask cycle in the kernel.
    let mut enable = 1;
    let mut missed = None;
    for round in 0..3 {
        // at most 5 s, then what the PL031 shows, rather than a boot that hangs
        // (once in a few boots through the update chooser on VirtualBox). from before
        // the match too: a match that never raised RIS re-armed every second for ever.
        let deadline = crate::counter() + 5 * crate::counter_hz();
        let late = |r: u32| (round, r, read(MIS), read(IMSC), read(DR), read(MR));
        write(IMSC, enable ^ 1);
        write(ICR, 1);
        // The match is missed if the second ticks between reading DR and writing MR: then arm
        // again (this hung the test now and then, on both targets).
        loop {
            let target = read(DR).wrapping_add(1);
            write(MR, target);
            while read(RIS) == 0 && (read(DR).wrapping_sub(target) as i32) <= 0 {
                core::hint::spin_loop();
            }
            if read(RIS) != 0 || crate::counter() > deadline {
                break;
            }
        }
        if read(RIS) == 0 {
            missed = Some(late(0));
            break;
        }
        write(IMSC, enable);
        if read(MIS) == 0 {
            enable ^= 1;
            write(IMSC, enable);
        }
        while ntfn.poll().1 == 0 {
            if crate::counter() > deadline {
                missed = Some(late(read(RIS)));
                break;
            }
            core::hint::spin_loop();
        }
        if missed.is_some() {
            break;
        }
        write(IMSC, enable ^ 1); // drop the line before the kernel unmasks the IRQ on ack
        handler.irq_handler_ack().expect("ack IRQ");
    }
    res::delete(irq).expect("delete IRQ handler");
    let quirk = if enable == 0 {
        " (PL031 with inverted IMSC)"
    } else {
        ""
    };
    match missed {
        None => log::info!("irq: 3 RTC interrupts delivered to init and acked{quirk}"),
        Some((round, ris, mis, imsc, dr, mr)) => log::error!(
            "irq: RTC interrupt {round} did not come within 5 s (RIS={ris} MIS={mis} IMSC={imsc} DR={dr} MR={mr} enable={enable}): FAIL"
        ),
    }

    let me = sel4::init_thread::slot::TCB.cap();
    for (i, stack) in (STACKS..).step_by(1 << 20).take(2).enumerate() {
        let tcb = res::with(|r| -> Result<Slot, Error> {
            vspace::map_ram(r, TEST, stack, STACK, PageSize::Small, Rights::RW)?;
            r.alloc(TEST, ObjectBlueprint::Tcb)
        })
        .expect("thread objects");
        let tcb = cap::<sel4::cap_type::Tcb>(tcb);
        let cnode_bits = res::CNODE_SLOTS.trailing_zeros() as usize;
        tcb.tcb_configure(
            sel4::init_thread::slot::CNODE.cap(),
            sel4::CNodeCapData::new(0, sel4::WORD_SIZE - cnode_bits),
            vspace,
            0,
            sel4::init_thread::slot::NULL.cap().cast(),
        )
        .expect("configure thread");
        // Same priority for both, below init: init waits, they share the CPU in 10 ms slices
        // (MCS: budget = period, round-robin).
        res::schedule(tcb.bits() as Slot, TEST, 100, 10_000, 10_000, None).expect("schedule");
        let mut ctx = sel4::UserContext::default();
        *ctx.pc_mut() = spinner as *const () as sel4::Word;
        *ctx.sp_mut() = (stack + STACK) as sel4::Word;
        *ctx.c_param_mut(0) = i as sel4::Word;
        *ctx.c_param_mut(1) = ntfn.bits();
        tcb.tcb_write_all_registers(true, &mut ctx)
            .expect("start thread");
    }
    ntfn.wait();
    let spins = SPINS.each_ref().map(|c| c.load(Ordering::Relaxed));
    let [a, b] = FIRST_RUN.each_ref().map(|c| c.load(Ordering::Relaxed));
    let slice_us = a.abs_diff(b) * 1_000_000 / crate::counter_hz();
    // Deleting the TCBs stops the threads.
    res::with(|r| r.free_owner(TEST)).expect("free_owner");
    log::info!(
        "preemption: two never-blocking threads both ran ({} and {} spins), time slice {} us",
        spins[0],
        spins[1],
        slice_us
    );
    // A 10 ms slice. Without the CNTFRQ scaling (ADR-47) it would be ~26 ms on HVF. Under TCG
    // (`--assured`) the emulated CPU adds up to ~5 ms (15.05 ms seen).
    assert!(
        slice_us < 20_000,
        "time slice {slice_us} us: kernel tick wrong?"
    );
}

/// `mcs_timer`'s target, shared with its timer thread.
static TIMER_TARGET: AtomicU64 = AtomicU64::new(u64::MAX);

/// ADR-47: one-shot sleeps on MCS, as `devices` makes them: a thread whose
/// scheduling context's period is the sleep, yielding until its next replenishment.
pub fn mcs_timer() {
    const STACK_AT: usize = 0x50_0020_0000;
    const STACK: usize = 16 << 10;
    let hz = crate::counter_hz();
    let vspace = sel4::init_thread::slot::VSPACE.cap();
    let (arm, fire, tcb) = res::with(|r| -> Result<(Slot, Slot, Slot), Error> {
        vspace::map_ram(r, TEST, STACK_AT, STACK, PageSize::Small, Rights::RW)?;
        Ok((
            r.alloc(TEST, ObjectBlueprint::Notification)?,
            r.alloc(TEST, ObjectBlueprint::Notification)?,
            r.alloc(TEST, ObjectBlueprint::Tcb)?,
        ))
    })
    .expect("timer thread objects");
    let thread = cap::<sel4::cap_type::Tcb>(tcb);
    let cnode_bits = res::CNODE_SLOTS.trailing_zeros() as usize;
    thread
        .tcb_configure(
            sel4::init_thread::slot::CNODE.cap(),
            sel4::CNodeCapData::new(0, sel4::WORD_SIZE - cnode_bits),
            vspace,
            0,
            sel4::init_thread::slot::NULL.cap().cast(),
        )
        .expect("configure timer thread");
    let us = usertimer::BUDGET_US;
    // init's priority: it runs when init blocks or yields.
    let sc = res::schedule(tcb, TEST, 255, us, 2 * us, None).expect("timer thread context");
    let mut ctx = sel4::UserContext::default();
    *ctx.pc_mut() = usertimer::thread as *const () as sel4::Word;
    *ctx.sp_mut() = (STACK_AT + STACK) as sel4::Word;
    *ctx.c_param_mut(0) = crate::kernel::cptr(arm).bits();
    *ctx.c_param_mut(1) = crate::kernel::cptr(fire).bits();
    *ctx.c_param_mut(2) = &TIMER_TARGET as *const AtomicU64 as sel4::Word;
    thread
        .tcb_write_all_registers(true, &mut ctx)
        .expect("start timer thread");
    let timer = usertimer::Timer {
        sched_control: res::sched_control().bits(),
        sc: crate::kernel::cptr(sc).bits(),
        tcb: crate::kernel::cptr(tcb).bits(),
        arm: crate::kernel::cptr(arm).bits(),
        target: &TIMER_TARGET,
        hz,
    };
    let arm_in = |us: u64| {
        let deadline = crate::counter() + us * hz / 1_000_000;
        sel4::with_ipc_buffer_mut(|b| timer.arm(b.inner_mut(), deadline)).expect("arm the timer");
    };
    let fire = cap::<sel4::cap_type::Notification>(fire);
    for ms in [1u64, 10, 50, 100] {
        // Never early; late by host scheduling jitter only (no tick any more). A busy Mac
        // sometimes stalls the VM far longer (178 ms seen once): try again then.
        let mut took = 0;
        for _ in 0..3 {
            let start = crate::counter();
            arm_in(ms * 1000);
            fire.wait();
            took = (crate::counter() - start) * 1_000_000 / hz;
            assert!(
                took >= ms * 1000,
                "sleep {ms} ms woke early, after {took} us"
            );
            if took <= ms * 1000 + 25_000 {
                break;
            }
            log::warn!("mcs timer: asked {ms} ms, woke after {took} us (host stall?); again");
        }
        assert!(
            took <= ms * 1000 + 25_000,
            "sleep {ms} ms woke after {took} us"
        );
        log::info!("mcs timer: asked {ms} ms, woke after {took} us");
    }
    // Armed for 1 s (the thread runs and sleeps while init yields), then for 20 ms: the later
    // arm wins, with one signal.
    let start = crate::counter();
    arm_in(1_000_000);
    sel4::sys::seL4_Yield();
    arm_in(20_000);
    fire.wait();
    let took = (crate::counter() - start) * 1_000_000 / hz;
    assert!(
        (20_000..500_000).contains(&took),
        "re-armed 20 ms after 1 s, woke after {took} us"
    );
    log::info!("mcs timer: re-armed 1 s to 20 ms, woke after {took} us");
    // Disarmed: no signal.
    arm_in(5_000);
    timer.disarm();
    let start = crate::counter();
    arm_in(30_000);
    fire.wait();
    let took = (crate::counter() - start) * 1_000_000 / hz;
    assert!(
        took >= 30_000,
        "disarmed, then armed for 30 ms: woke after {took} us"
    );
    res::with(|r| r.free_owner(TEST)).expect("free");
    log::info!("MCS TIMER: PASS");
}
