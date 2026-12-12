//! ADR-61: first, a software watchdog on every machine (VirtualBox has no hardware
//! one): a thread of `devices` with a 1 s period at the top priority resets the machine (PSCI)
//! 45 s after the last feed. It catches a hung `init`, `svcmgr` or service, not a hung kernel.
//!
//! ADR-60: the hardware watchdog, where the machine has one (QEMU's Intel 6300ESB,
//! `-device i6300esb`; VirtualBox ARM has none). Armed at start with a long first timeout (the
//! boot), then fed by `svcmgr` (`WATCHDOG`) each time `init` answered it: if the kernel,
//! `init`, `devices` or `svcmgr` stops, nobody feeds it and the machine is reset. Locked when
//! armed (no one can disable it again, a restarted `devices` included).

use core::sync::atomic::{AtomicU64, Ordering};

use abi::PciInfo;
use libos::sel4::{seL4_ARM_SMCContext, seL4_IPCBuffer, seL4_Word};

const VENDOR: u16 = 0x8086;
const DEVICE: u16 = 0x25ab;
/// PCI configuration: interrupt type, clock and reboot (16 bits); lock and enable (8 bits).
const CONFIG: usize = 0x60;
const LOCK: usize = 0x68;
/// `CONFIG`: no first-stage interrupt (seOS wants only the reset), 1 kHz clock, reboot on.
const INT_NONE: u16 = 3;
const ENABLE: u8 = 1 << 1;
const LOCKED: u8 = 1;
/// Registers: the two stages' preloads, and reload (with its unlock sequence).
const TIMER1: usize = 0x0;
const TIMER2: usize = 0x4;
const RELOAD: usize = 0xc;
const UNLOCK: [u16; 2] = [0x80, 0x86];
const PING: u16 = 1 << 8;

/// Each stage, in ticks of the 1 kHz clock (one tick is 2^15 × 30 ns, about 1 ms): the boot's
/// (until `svcmgr` first feeds it), then the running system's. Two stages run one after the
/// other: 5 minutes at boot, 1 minute after.
const BOOT_TICKS: u32 = 150_000;
const RUN_TICKS: u32 = 30_000;

pub struct Watchdog {
    regs: usize,
    running: bool,
}

impl Watchdog {
    /// Arms the machine's watchdog, if it has one.
    pub fn start(devices: &[PciInfo]) -> Result<Watchdog, &'static str> {
        let dev = devices
            .iter()
            .find(|d| d.vendor == VENDOR && d.device == DEVICE)
            .ok_or("none")?;
        // sysinit maps it read-write and never lets it master the bus: it cannot DMA.
        let regs = libos::sys::map_pci(dev.bdf, 0).map_err(|_| "registers")?;
        let w = Watchdog {
            regs,
            running: false,
        };
        crate::pci::write16(dev.bdf, CONFIG, INT_NONE);
        w.preload(BOOT_TICKS);
        crate::pci::write8(dev.bdf, LOCK, ENABLE | LOCKED);
        w.ping();
        Ok(w)
    }

    fn write16(&self, off: usize, v: u16) {
        // SAFETY: its BAR 0 (16 bytes), mapped read-write by sysinit for devices.
        unsafe { core::ptr::write_volatile((self.regs + off) as *mut u16, v) }
    }

    fn write32(&self, off: usize, v: u32) {
        // SAFETY: as `write16`.
        unsafe { core::ptr::write_volatile((self.regs + off) as *mut u32, v) }
    }

    /// Each register write after the unlock sequence.
    fn unlock(&self) {
        for v in UNLOCK {
            self.write16(RELOAD, v);
        }
    }

    fn preload(&self, ticks: u32) {
        self.unlock();
        self.write32(TIMER1, ticks);
        self.unlock();
        self.write32(TIMER2, ticks);
    }

    fn ping(&self) {
        self.unlock();
        self.write16(RELOAD, PING);
    }

    /// `svcmgr` is alive and `init` answered it: the timeout starts again (the running one's,
    /// from the first time on).
    pub fn feed(&mut self) {
        if !self.running {
            self.preload(RUN_TICKS);
            self.running = true;
        }
        self.ping();
    }
}

/// The software watchdog's limits: 45 s once fed (the hardware one, a minute, stays the last
/// resort), 4.5 minutes for the boot (before the hardware one's 5).
const SOFT_RUN_S: u64 = 45;
const SOFT_BOOT_S: u64 = 270;

/// The counter's value at which the watchdog thread resets the machine; each feed moves it.
static DEADLINE: AtomicU64 = AtomicU64::new(u64::MAX);
/// The thread's stack (16-byte aligned).
static mut STACK: [u128; 128] = [0; 128];

fn counter() -> u64 {
    let c: u64;
    // SAFETY: reads the virtual counter, which seL4 exports to user mode.
    unsafe { core::arch::asm!("mrs {}, cntvct_el0", out(reg) c) };
    c
}

/// Starts the software watchdog thread `init` made, with the boot's limit.
pub fn start_soft(hz: u64) {
    DEADLINE.store(counter() + SOFT_BOOT_S * hz, Ordering::Release);
    let top = core::ptr::addr_of_mut!(STACK) as usize + size_of::<[u128; 128]>();
    let regs = libos::sel4::seL4_UserContext {
        pc: soft as *const () as seL4_Word,
        sp: top as seL4_Word,
        x0: &DEADLINE as *const AtomicU64 as seL4_Word,
        ..Default::default()
    };
    let count = size_of::<libos::sel4::seL4_UserContext>() / size_of::<seL4_Word>();
    let err = crate::ipc().seL4_TCB_WriteRegisters(
        abi::CAP_WATCHDOG_TCB as seL4_Word,
        1,
        0,
        count as seL4_Word,
        &regs,
    );
    assert_eq!(err, 0, "devices: cannot start its watchdog thread");
}

/// A feed: the next 45 s are allowed.
pub fn feed_soft(hz: u64) {
    DEADLINE.store(counter() + SOFT_RUN_S * hz, Ordering::Release);
}

/// Test builds (`wdtest hw`): the software watchdog stops, so that only the hardware one is left.
pub fn stop_soft() {
    crate::ipc().seL4_TCB_Suspend(abi::CAP_WATCHDOG_TCB as seL4_Word);
}

/// The watchdog thread: checks once a period (its scheduling context's 1 s), resets when due.
/// Registers, its stack and its own IPC buffer only.
extern "C" fn soft(deadline: &'static AtomicU64) -> ! {
    loop {
        if counter() >= deadline.load(Ordering::Acquire) {
            // SAFETY: init maps this thread's own IPC buffer there; no one else uses it.
            let ipc = unsafe { &mut *(abi::WATCHDOG_IPC as *mut seL4_IPCBuffer) };
            // SAFETY: a plain register block; all-zero is valid.
            let mut args: seL4_ARM_SMCContext = unsafe { core::mem::zeroed() };
            args.x0 = crate::PSCI_SYSTEM_RESET;
            let mut out: seL4_ARM_SMCContext = unsafe { core::mem::zeroed() };
            ipc.seL4_ARM_SMC_Call(abi::CAP_SMC as seL4_Word, &args, &mut out);
        }
        libos::sel4::seL4_Yield();
    }
}
