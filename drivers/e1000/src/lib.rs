//! Intel 82574L (`e1000e`) and 82576 (`igb`), one receive and one transmit queue,
//! interrupts on INTx. Legacy descriptors, except the 82576's receive ones: advanced, one buffer
//! each (QEMU's model has no legacy receive). Datasheets: "Intel 82574 GbE Controller Family"
//! and "Intel 82576EB Gigabit Ethernet Controller", sections 7.1 (receive), 7.2 (transmit) and
//! the register chapters.
//!
//! The card is programmed through `dmaguard` (ADR-51): its registers are mapped read-only here,
//! writes go through `Guard::write`; the real rings are control objects the card writes back
//! into (read in place), and the driver fills shadows of them in its DMA region that
//! `Guard::sync` copies, checks and shows to the card with the tail register.
#![no_std]

use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{Ordering, fence};

use dmacheck::e1000 as kind;

/// The system's side: register writes and the rings, through `dmaguard`.
pub trait Guard {
    /// Writes `value` to register `reg` (BAR 0).
    fn write(&self, reg: usize, value: u32);
    /// A control object of `kind` and `bytes`, with the driver's shadow of it at DMA region
    /// offset `shadow`: its offset in the control zone.
    fn object(&self, kind: u8, bytes: usize, shadow: usize) -> usize;
    /// Shows the ring whose object is at control offset `ring` to the card, up to `tail`.
    fn sync(&self, ring: usize, tail: u32);
    /// The control zone: where it is mapped here (read-only), its physical address.
    fn control(&self) -> (usize, u64);
    /// The caches around DMA (ADR-58): before the card reads `[va, va + len)` here.
    fn clean(&self, va: usize, len: usize);
    /// Before the card writes `[va, va + len)`, and before reading what it wrote.
    fn clean_invalidate(&self, va: usize, len: usize);
}

/// Which card.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Model {
    /// 82574L.
    E1000e,
    /// 82576.
    Igb,
}

const CTRL: usize = 0x0000;
const STATUS: usize = 0x0008;
const MDIC: usize = 0x0020;
const ICR: usize = 0x00c0;
const IMS: usize = 0x00d0;
const IMC: usize = 0x00d8;
const RCTL: usize = 0x0100;
const TCTL: usize = 0x0400;
/// Queue 0's base (low, high) and length, then the 82576's `SRRCTL`; the 82576's registers
/// are at their own place (the 82574L's offsets are aliases there).
const fn queues(model: Model) -> [usize; 2] {
    match model {
        Model::E1000e => [0x2800, 0x3800],
        Model::Igb => [0xc000, 0xe000],
    }
}
const RAL0: usize = 0x5400;
const RAH0: usize = 0x5404;

const CTRL_RST: u32 = 1 << 26;
const STATUS_LU: u32 = 1 << 1;
/// RCTL: enable, multicast promiscuous (mDNS), broadcast, strip the CRC; 2048-byte buffers.
const RCTL_BITS: u32 = 1 << 1 | 1 << 4 | 1 << 15 | 1 << 26;
/// TCTL: enable, pad short frames, collision threshold 15 and distance 63 (full duplex).
const TCTL_BITS: u32 = 1 << 1 | 1 << 3 | 0xf << 4 | 0x3f << 12;
/// Interrupts: transmit written back, link change, receive minimum threshold, overrun, timer.
pub const IMS_BITS: u32 = 1 << 0 | 1 << 2 | 1 << 4 | 1 << 6 | 1 << 7;
/// ICR: the link changed.
pub const ICR_LSC: u32 = 1 << 2;
/// 82576 `SRRCTL`: advanced one-buffer descriptors, 2048-byte buffers.
const SRRCTL: u32 = 1 << 25 | 2;
/// 82576 `MDIC`: write PHY 1's control register (1000 Mb/s full duplex, autonegotiation on and
/// restarted). Its reset leaves the link down until then.
const MDIC_AUTONEG: u32 = 1 << 26 | 1 << 21 | 0x1340;

/// Descriptors each way.
pub const QUEUE: usize = 64;
const RX_BUF: usize = kind::RX_BUF as usize;
/// A frame to send: one Ethernet frame without its CRC (the card adds it).
pub const TX_BUF: usize = 1536;
/// The DMA region: the two shadows (a page each), then the receive and transmit buffers.
const RX_SHADOW: usize = 0;
const TX_SHADOW: usize = 4096;
const RX_BUFS: usize = 8192;
const TX_BUFS: usize = RX_BUFS + QUEUE * RX_BUF;
/// Bytes of the DMA region the driver uses (232 KiB: a 256 KiB piece).
pub const AREA: usize = TX_BUFS + QUEUE * TX_BUF;

/// Descriptor status: done; end of packet. Receive errors: legacy CE, SE, SEQ, CXE, RXE (not
/// the checksum ones); advanced RXE. Transmit command: end of packet, insert the CRC, report
/// status.
const DD: u32 = 1 << 0;
const EOP: u32 = 1 << 1;
const LEGACY_ERRORS: u32 = 0x97 << 8;
const ADVANCED_ERRORS: u32 = 1 << 29;
const TX_CMD: u8 = 1 << 0 | 1 << 1 | 1 << 3;

struct Ring {
    /// The real ring (read-only here) and its control offset.
    real: usize,
    object: usize,
}

pub struct E1000<G: Guard> {
    guard: G,
    model: Model,
    regs: usize,
    /// The DMA region: where it is mapped, its physical address.
    dma: usize,
    dma_pa: u64,
    rx: Ring,
    tx: Ring,
    /// The next receive descriptor the card fills.
    rx_next: usize,
    /// Transmit: the next free descriptor, the oldest one the card has not written back, and
    /// the tail last shown to the card.
    tx_tail: usize,
    tx_clean: usize,
    tx_shown: usize,
}

impl<G: Guard> E1000<G> {
    /// Resets the card at `regs` (BAR 0, mapped read-only) and starts both queues, with the DMA
    /// region (`AREA` bytes) at `dma` here and `dma_pa` for the card.
    pub fn new(
        guard: G,
        model: Model,
        regs: usize,
        dma: usize,
        dma_pa: u64,
    ) -> Result<Self, &'static str> {
        let mut card = E1000 {
            guard,
            model,
            regs,
            dma,
            dma_pa,
            rx: Ring { real: 0, object: 0 },
            tx: Ring { real: 0, object: 0 },
            rx_next: 0,
            tx_tail: 0,
            tx_clean: 0,
            tx_shown: 0,
        };
        card.guard.write(IMC, !0);
        card.guard.write(CTRL, card.read(CTRL) | CTRL_RST);
        // The reset takes about 1 µs on hardware (datasheet 4.6.1); QEMU's is done at once.
        if !(0..1_000_000).any(|_| card.read(CTRL) & CTRL_RST == 0) {
            return Err("the card did not come out of reset");
        }
        card.guard.write(IMC, !0);
        card.read(ICR);
        if card.read(RAH0) & 1 << 31 == 0 {
            return Err("no MAC address (RAH0 not valid)");
        }
        let [rx, tx] = queues(model);
        if model == Model::Igb {
            card.guard.write(rx + 0xc, SRRCTL);
            card.guard.write(MDIC, MDIC_AUTONEG);
        }
        let (control, control_pa) = card.guard.control();
        for (k, shadow) in [RX_SHADOW, TX_SHADOW].into_iter().enumerate() {
            let object = card
                .guard
                .object([kind::RX_RING, kind::TX_RING][k], QUEUE * 16, shadow);
            let pa = control_pa + object as u64;
            let regs = [rx, tx][k];
            card.guard.write(regs, pa as u32);
            card.guard.write(regs + 4, (pa >> 32) as u32);
            card.guard.write(regs + 8, (QUEUE * 16) as u32);
            let ring = Ring {
                real: control + object,
                object,
            };
            if k == 0 {
                card.rx = ring
            } else {
                card.tx = ring
            }
        }
        // Descriptor i holds buffer i for good: a shadow entry is written once here and copied
        // again each time its descriptor is given back to the card.
        for i in 0..QUEUE {
            let pa = card.dma_pa + (RX_BUFS + i * RX_BUF) as u64;
            card.shadow(RX_SHADOW, i, pa, 0, 0);
        }
        card.guard.write(RCTL, RCTL_BITS);
        // All but one: a tail equal to the head would mean an empty ring.
        card.guard.sync(card.rx.object, QUEUE as u32 - 1);
        card.guard.write(TCTL, TCTL_BITS);
        Ok(card)
    }

    fn read(&self, reg: usize) -> u32 {
        // SAFETY: BAR 0 is mapped at `regs` (device memory) for the driver's life; every
        // register used is a 32-bit one inside it.
        unsafe { read_volatile((self.regs + reg) as *const u32) }
    }

    /// Writes descriptor `i` of the shadow at `shadow`: address, length, command.
    fn shadow(&mut self, shadow: usize, i: usize, pa: u64, len: u16, cmd: u8) {
        let at = self.dma + shadow + i * 16;
        // SAFETY: the shadows are pages of the DMA region, mapped read-write here; the card
        // never reads them (dmaguard copies them into the real ring).
        unsafe {
            write_volatile(at as *mut u64, pa);
            write_volatile((at + 8) as *mut u64, len as u64 | (cmd as u64) << 24);
        }
    }

    /// The second half of descriptor `i` of a real ring, which the card writes back into: a
    /// legacy descriptor's length (bits 0-15), status (32-39) and errors (40-47); an advanced
    /// receive descriptor's status and errors (0-31) and length (32-47).
    fn written_back(&self, ring: &Ring, i: usize) -> u64 {
        self.guard.clean_invalidate(ring.real + i * 16, 16);
        // SAFETY: the real ring is a control object mapped read-only here.
        unsafe { read_volatile((ring.real + i * 16 + 8) as *const u64) }
    }

    /// Receive descriptor `i`'s status (DD, EOP, errors as `*_ERRORS`) and length.
    fn received(&self, i: usize) -> (u32, usize) {
        let w = self.written_back(&self.rx, i);
        match self.model {
            Model::E1000e => ((w >> 32) as u32 & 0xffff, w as u16 as usize),
            Model::Igb => (w as u32, (w >> 32) as u16 as usize),
        }
    }

    pub fn mac_address(&self) -> [u8; 6] {
        let (lo, hi) = (self.read(RAL0).to_le_bytes(), self.read(RAH0).to_le_bytes());
        [lo[0], lo[1], lo[2], lo[3], hi[0], hi[1]]
    }

    pub fn link_up(&self) -> bool {
        self.read(STATUS) & STATUS_LU != 0
    }

    pub fn enable_interrupts(&mut self) {
        self.guard.write(IMS, IMS_BITS);
    }

    /// Reads (and so clears) the interrupt causes: the card lowers its line.
    pub fn ack_interrupt(&mut self) -> u32 {
        self.read(ICR)
    }

    /// Hands each received frame to `f`, then gives the descriptors back to the card.
    pub fn receive(&mut self, mut f: impl FnMut(&[u8])) {
        let start = self.rx_next;
        loop {
            let (status, len) = self.received(self.rx_next);
            if status & DD == 0 {
                break;
            }
            // The frame's bytes after its written-back descriptor.
            fence(Ordering::Acquire);
            let errors = match self.model {
                Model::E1000e => LEGACY_ERRORS,
                Model::Igb => ADVANCED_ERRORS,
            };
            // A frame with errors, or longer than a buffer (spread over several), is dropped.
            if status & EOP != 0 && status & errors == 0 && len <= RX_BUF {
                let at = self.dma + RX_BUFS + self.rx_next * RX_BUF;
                self.guard.clean_invalidate(at, len);
                // SAFETY: buffer `rx_next` of the DMA region, which the card filled and holds no
                // more (its descriptor is done and not given back yet).
                f(unsafe { core::slice::from_raw_parts(at as *const u8, len) });
            }
            self.rx_next = (self.rx_next + 1) % QUEUE;
        }
        if self.rx_next != start {
            self.guard
                .sync(self.rx.object, ((self.rx_next + QUEUE - 1) % QUEUE) as u32);
        }
    }

    /// Whether a frame can be queued: descriptors the card has sent are taken back first.
    pub fn can_send(&mut self) -> bool {
        while self.tx_clean != self.tx_shown
            && self.written_back(&self.tx, self.tx_clean) >> 32 & DD as u64 != 0
        {
            self.tx_clean = (self.tx_clean + 1) % QUEUE;
        }
        (self.tx_tail + 1) % QUEUE != self.tx_clean
    }

    /// Queues `frame` (at most `TX_BUF` bytes, cut otherwise); the card sees it at `flush`.
    /// Call only when `can_send`.
    pub fn send(&mut self, frame: &[u8]) {
        let n = frame.len().min(TX_BUF);
        let i = self.tx_tail;
        let off = TX_BUFS + i * TX_BUF;
        // SAFETY: buffer `i` of the DMA region; its descriptor is not the card's (`can_send`).
        unsafe { core::slice::from_raw_parts_mut((self.dma + off) as *mut u8, n) }
            .copy_from_slice(&frame[..n]);
        self.guard.clean(self.dma + off, n);
        self.shadow(TX_SHADOW, i, self.dma_pa + off as u64, n as u16, TX_CMD);
        self.tx_tail = (i + 1) % QUEUE;
    }

    /// Shows the queued frames to the card.
    pub fn flush(&mut self) {
        if self.tx_tail != self.tx_shown {
            self.guard.sync(self.tx.object, self.tx_tail as u32);
            self.tx_shown = self.tx_tail;
        }
    }

    /// Test builds (dmatest): a frame sent from `pa`, outside the DMA region;
    /// `dmaguard` refuses it.
    pub fn attack(&mut self, pa: u64) {
        let i = self.tx_tail;
        self.shadow(TX_SHADOW, i, pa, 64, TX_CMD);
        self.guard.sync(self.tx.object, ((i + 1) % QUEUE) as u32);
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::cell::RefCell;
    use std::vec::Vec;

    const DMA_PA: u64 = 0x4000_0000;
    const CONTROL_PA: u64 = 0x5000_0000;

    /// `dmaguard`'s part: each `sync` copies the shadow from the old tail to the new one into
    /// the real ring (as `dmaguard` does after its checks).
    struct Fake {
        dma: usize,
        control: usize,
        /// Objects: control offset, shadow offset, tail.
        rings: RefCell<Vec<(usize, usize, u32)>>,
        writes: RefCell<Vec<(usize, u32)>>,
    }

    impl Guard for &Fake {
        fn write(&self, reg: usize, value: u32) {
            self.writes.borrow_mut().push((reg, value));
        }
        fn object(&self, _kind: u8, _bytes: usize, shadow: usize) -> usize {
            let mut rings = self.rings.borrow_mut();
            let at = rings.len() * 4096;
            rings.push((at, shadow, 0));
            rings.last().unwrap().0
        }
        fn sync(&self, ring: usize, tail: u32) {
            let mut rings = self.rings.borrow_mut();
            let r = rings.iter_mut().find(|r| r.0 == ring).unwrap();
            while r.2 != tail {
                let (from, to) = (
                    self.dma + r.1 + r.2 as usize * 16,
                    self.control + r.0 + r.2 as usize * 16,
                );
                unsafe { core::ptr::copy_nonoverlapping(from as *const u8, to as *mut u8, 16) };
                r.2 = (r.2 + 1) % QUEUE as u32;
            }
        }
        fn control(&self) -> (usize, u64) {
            (self.control, CONTROL_PA)
        }
        fn clean(&self, _va: usize, _len: usize) {}
        fn clean_invalidate(&self, _va: usize, _len: usize) {}
    }

    fn mem(bytes: usize) -> usize {
        std::boxed::Box::leak(std::vec![0u8; bytes].into_boxed_slice()).as_mut_ptr() as usize
    }

    #[test]
    fn rings() {
        for model in [Model::E1000e, Model::Igb] {
            rings_of(model);
        }
    }

    /// The card writes back receive descriptor `i`: length, and an error or not.
    fn fill(model: Model, at: usize, len: u16, error: bool) {
        let w = match model {
            Model::E1000e => len as u64 | ((DD | EOP) as u64) << 32 | (error as u64) << 40,
            Model::Igb => (DD | EOP | (error as u32) << 29) as u64 | (len as u64) << 32,
        };
        unsafe { write_volatile((at + 8) as *mut u64, w) };
    }

    fn rings_of(model: Model) {
        let regs = mem(0x10000);
        unsafe { write_volatile((regs + RAH0) as *mut u32, 1 << 31 | 0x5634) };
        unsafe { write_volatile((regs + RAL0) as *mut u32, 0x1200_5452) };
        let fake = Fake {
            dma: mem(AREA),
            control: mem(8192),
            rings: RefCell::new(Vec::new()),
            writes: RefCell::new(Vec::new()),
        };
        let mut card = E1000::new(&fake, model, regs, fake.dma, DMA_PA).unwrap();
        assert_eq!(card.mac_address(), [0x52, 0x54, 0x00, 0x12, 0x34, 0x56]);
        let [rxq, txq] = queues(model);
        assert!(fake.writes.borrow().contains(&(rxq, CONTROL_PA as u32)));
        assert!(
            fake.writes
                .borrow()
                .contains(&(txq, CONTROL_PA as u32 + 4096))
        );
        assert_eq!(
            fake.writes.borrow().contains(&(rxq + 0xc, SRRCTL)),
            model == Model::Igb
        );
        // 63 receive descriptors given, each with its own buffer.
        assert_eq!(fake.rings.borrow()[0].2, QUEUE as u32 - 1);
        let rx = |i: usize| fake.control + i * 16;
        assert_eq!(
            unsafe { read_volatile(rx(5) as *const u64) },
            DMA_PA + (RX_BUFS + 5 * RX_BUF) as u64
        );
        // The card fills descriptors 0 (good) and 1 (an error): one frame comes out, both go back.
        unsafe {
            *((fake.dma + RX_BUFS) as *mut u8) = 0xab;
        }
        fill(model, rx(0), 60, false);
        fill(model, rx(1), 60, true);
        let mut got = Vec::new();
        card.receive(|f| got.push((f.len(), f[0])));
        assert_eq!(got, [(60, 0xab)]);
        assert_eq!(fake.rings.borrow()[0].2, 1);
        assert_eq!(
            unsafe { read_volatile((rx(0) + 8) as *const u64) },
            0,
            "given back clean"
        );
        // Transmit: 63 frames fit, then the card must write some back.
        let mut sent = 0;
        while card.can_send() {
            card.send(&[sent as u8; 100]);
            sent += 1;
        }
        assert_eq!(sent, QUEUE - 1);
        card.flush();
        let tx = |i: usize| fake.control + 4096 + i * 16;
        assert_eq!(fake.rings.borrow()[1].2, QUEUE as u32 - 1);
        assert_eq!(
            unsafe { read_volatile((tx(3) + 8) as *const u64) },
            100 | (TX_CMD as u64) << 24
        );
        for i in 0..10 {
            unsafe { write_volatile((tx(i) + 12) as *mut u8, DD as u8) };
        }
        let mut more = 0;
        while card.can_send() {
            card.send(&[0; 60]);
            more += 1;
        }
        assert_eq!(more, 10);
        card.flush();
        assert_eq!(fake.rings.borrow()[1].2, 9, "the tail wrapped");
    }
}
