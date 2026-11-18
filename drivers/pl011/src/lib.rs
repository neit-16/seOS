//! ARM PL011 UART, for `ui`: interrupt-driven input, output through the TX FIFO.
#![no_std]

use core::cell::Cell;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicBool, Ordering};

/// The UART stopped taking bytes: a VM's serial port with nothing attached (VirtualBox's
/// "Disconnected", the release OVA's setting) never drains its FIFO. Output is then dropped,
/// rather than waited on for ever.
static STUCK: AtomicBool = AtomicBool::new(false);
/// About a second of polling on a virtual UART (each read traps to the hypervisor).
const STUCK_POLLS: u32 = 200_000;
/// No UART answers at its address: a VM whose serial port is off (the release OVA's setting;
/// VirtualBox then removes the device, the DTB built into the kernel still names it). Nothing
/// is written or read.
static ABSENT: AtomicBool = AtomicBool::new(false);
/// PrimeCell identification: PeriphID0 is 0x11 for a PL011; CellID0-3 are 0D F0 05 B1.
const PERIPH_ID0: usize = 0xfe0;
const CELL_ID: usize = 0xff0;

const DR: usize = 0x000;
const FR: usize = 0x018;
const LCR_H: usize = 0x02c;
const CR: usize = 0x030;
const IMSC: usize = 0x038;
const ICR: usize = 0x044;

const FR_RXFE: u32 = 1 << 4;
const FR_TXFF: u32 = 1 << 5;
const FR_TXFE: u32 = 1 << 7;
const LCR_FEN: u32 = 1 << 4;
const LCR_WLEN8: u32 = 3 << 5;
const CR_UARTEN: u32 = 1 << 0;
const CR_TXE: u32 = 1 << 8;
const CR_RXE: u32 = 1 << 9;
/// Receive (FIFO level) and receive timeout interrupts: together they report every byte.
const RX_IRQS: u32 = (1 << 4) | (1 << 6);
/// Bytes written since the TX FIFO was last seen empty, at most: the smallest PL011 FIFO.
const TX_BURST: u32 = 16;

pub struct Pl011 {
    base: usize,
    /// Bytes written since the TX FIFO was last seen empty.
    queued: Cell<u32>,
}

impl Pl011 {
    /// # Safety
    /// `base` must map the UART's registers (device memory) for as long as the value lives,
    /// and nothing else may drive the UART meanwhile.
    pub unsafe fn new(base: usize) -> Pl011 {
        Pl011 {
            base,
            queued: Cell::new(0),
        }
    }

    fn read(&self, reg: usize) -> u32 {
        // SAFETY: `new`'s contract: base + reg is a mapped PL011 register.
        unsafe { read_volatile((self.base + reg) as *const u32) }
    }

    fn write(&self, reg: usize, v: u32) {
        // SAFETY: as above.
        unsafe { write_volatile((self.base + reg) as *mut u32, v) }
    }

    /// There is no UART (the program was told): every later call does nothing.
    pub fn disable() {
        ABSENT.store(true, Ordering::Relaxed);
    }

    /// Whether a PL011 answers at `base` (its PrimeCell ID); if not, every later call on any
    /// `Pl011` of this program does nothing.
    pub fn probe(&self) -> bool {
        let cell = [0x0d, 0xf0, 0x05, 0xb1];
        let ok = self.read(PERIPH_ID0) & 0xff == 0x11
            && (0..4).all(|i| self.read(CELL_ID + 4 * i) & 0xff == cell[i]);
        ABSENT.store(!ok, Ordering::Relaxed);
        ok
    }

    /// 8N1 with FIFOs, transmitter and receiver on, receive interrupts unmasked. The baud rate is
    /// left as firmware set it (irrelevant on virtual UARTs). `imsc_inverted`: the UART treats a
    /// set mask bit as "masked" (VirtualBox's emulation), so the mask is written inverted.
    pub fn init(&self, imsc_inverted: bool) {
        if ABSENT.load(Ordering::Relaxed) {
            return;
        }
        self.write(LCR_H, LCR_FEN | LCR_WLEN8);
        self.write(CR, CR_UARTEN | CR_TXE | CR_RXE);
        let all = 0x7ff;
        self.write(
            IMSC,
            if imsc_inverted {
                all & !RX_IRQS
            } else {
                RX_IRQS
            },
        );
    }

    // shortcut: waits on a full TX FIFO instead of a TX interrupt + ring buffer; virtual UARTs
    // drain instantly. Switch to TXIM if a real slow UART appears.
    // VirtualBox's PL011 never sets TXFF with FIFOs on and overwrites the oldest byte when the
    // FIFO is full (DevPL011.cpp), which lost output while the host was busy. So no more than
    // `TX_BURST` bytes go in before the FIFO is seen empty again.
    pub fn put(&self, b: u8) {
        if STUCK.load(Ordering::Relaxed) || ABSENT.load(Ordering::Relaxed) {
            return;
        }
        let mut polls = 0;
        loop {
            let fr = self.read(FR);
            if fr & FR_TXFE != 0 {
                self.queued.set(0);
            }
            if fr & FR_TXFF == 0 && self.queued.get() < TX_BURST {
                break;
            }
            polls += 1;
            if polls > STUCK_POLLS {
                STUCK.store(true, Ordering::Relaxed);
                return;
            }
            core::hint::spin_loop();
        }
        self.write(DR, b as u32);
        self.queued.set(self.queued.get() + 1);
    }

    /// The next received byte, if any.
    pub fn get(&self) -> Option<u8> {
        if ABSENT.load(Ordering::Relaxed) {
            return None;
        }
        (self.read(FR) & FR_RXFE == 0).then(|| self.read(DR) as u8)
    }

    /// Acknowledges the receive interrupts; call before draining the FIFO, so a byte arriving
    /// meanwhile raises them again.
    pub fn clear_rx_irq(&self) {
        self.write(ICR, RX_IRQS);
    }
}
