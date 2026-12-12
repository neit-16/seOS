//! ADR-60: the hardware watchdog, where the machine has one (QEMU's Intel 6300ESB,
//! `-device i6300esb`; VirtualBox ARM has none). Armed at start with a long first timeout (the
//! boot), then fed by `svcmgr` (`WATCHDOG`) each time `init` answered it: if the kernel,
//! `init`, `devices` or `svcmgr` stops, nobody feeds it and the machine is reset. Locked when
//! armed (no one can disable it again, a restarted `devices` included).

use abi::PciInfo;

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
