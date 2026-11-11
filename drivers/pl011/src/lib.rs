//! ARM PL011 UART, for `ui`: interrupt-driven input, output through the TX FIFO.
#![no_std]

use core::ptr::{read_volatile, write_volatile};

const DR: usize = 0x000;
const FR: usize = 0x018;
const LCR_H: usize = 0x02c;
const CR: usize = 0x030;
const IMSC: usize = 0x038;
const ICR: usize = 0x044;

const FR_RXFE: u32 = 1 << 4;
const FR_TXFF: u32 = 1 << 5;
const LCR_FEN: u32 = 1 << 4;
const LCR_WLEN8: u32 = 3 << 5;
const CR_UARTEN: u32 = 1 << 0;
const CR_TXE: u32 = 1 << 8;
const CR_RXE: u32 = 1 << 9;
/// Receive (FIFO level) and receive timeout interrupts: together they report every byte.
const RX_IRQS: u32 = (1 << 4) | (1 << 6);

pub struct Pl011 {
    base: usize,
}

impl Pl011 {
    /// # Safety
    /// `base` must map the UART's registers (device memory) for as long as the value lives,
    /// and nothing else may drive the UART meanwhile.
    pub unsafe fn new(base: usize) -> Pl011 {
        Pl011 { base }
    }

    fn read(&self, reg: usize) -> u32 {
        // SAFETY: `new`'s contract: base + reg is a mapped PL011 register.
        unsafe { read_volatile((self.base + reg) as *const u32) }
    }

    fn write(&self, reg: usize, v: u32) {
        // SAFETY: as above.
        unsafe { write_volatile((self.base + reg) as *mut u32, v) }
    }

    /// 8N1 with FIFOs, transmitter and receiver on, receive interrupts unmasked. The baud rate is
    /// left as firmware set it (irrelevant on virtual UARTs). `imsc_inverted`: the UART treats a
    /// set mask bit as "masked" (VirtualBox's emulation), so the mask is written inverted.
    pub fn init(&self, imsc_inverted: bool) {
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
    pub fn put(&self, b: u8) {
        while self.read(FR) & FR_TXFF != 0 {
            core::hint::spin_loop();
        }
        self.write(DR, b as u32);
    }

    /// The next received byte, if any.
    pub fn get(&self) -> Option<u8> {
        (self.read(FR) & FR_RXFE == 0).then(|| self.read(DR) as u8)
    }

    /// Acknowledges the receive interrupts; call before draining the FIFO, so a byte arriving
    /// meanwhile raises them again.
    pub fn clear_rx_irq(&self) {
        self.write(ICR, RX_IRQS);
    }
}
