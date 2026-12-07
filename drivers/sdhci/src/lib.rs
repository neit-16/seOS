//! SD cards behind an SD host controller (SDHCI): one card in slot 0, 1-bit bus,
//! reads and writes of up to 64 KiB through ADMA2 (32-bit addresses), completions by
//! interrupt. No allocation. Same contract as `nvme`: the caller places data buffers in the
//! DMA region after [`RESERVED`]; registers are read here and written through `dmaguard`
//! ([`Guard`], ADR-51), which also checks the descriptor table (`dmacheck::sdhci`).
//!
//! The controller runs one command at a time: requests wait in a queue and start one after
//! the other (`flush` starts the next, `complete` finishes the running one).
#![no_std]

use core::ptr::read_volatile;

use dmacheck::sdhci as adma;

pub const PAGE: usize = 4096;
pub const MAX_IO: usize = 64 << 10;
/// As `nvme::RESERVED`, so `fs` lays out its cache the same way: the table's shadow is the
/// first page.
pub const RESERVED: usize = 6 * PAGE;
/// Requests waiting or running.
pub const QUEUE: usize = 32;
const BLOCK: usize = 512;
const TABLE_SHADOW: usize = 0;

/// How the driver reaches the controller through `dmaguard` (ADR-51).
pub trait Guard {
    /// Writes `width` bytes (1, 2 or 4) of `value` to controller register `reg` (BAR 0).
    fn write(&self, reg: usize, width: u8, value: u32);
    /// A control object of `kind` and `bytes`, with the driver's shadow at DMA region offset
    /// `shadow`: its offset in the control zone.
    fn object(&self, kind: u8, bytes: usize, shadow: Option<usize>) -> usize;
    /// Shows the descriptor table at control offset `table` to the controller: its first
    /// `entries` entries, copied from the shadow and checked.
    fn sync(&self, table: usize, entries: u16);
    /// The control zone: where it is mapped here (read-only), its physical address.
    fn control(&self) -> (usize, u64);
}

// Registers (SD Host Controller Simplified Specification, version 2).
const BLKSIZE: usize = 0x04;
const ARGUMENT: usize = 0x08;
const TRNMOD: usize = 0x0c;
const RESPONSE: usize = 0x10;
const PRNSTS: usize = 0x24;
const HOSTCTL: usize = 0x28;
const PWRCON: usize = 0x29;
const CLKCON: usize = 0x2c;
const TIMEOUTCON: usize = 0x2e;
const SWRST: usize = 0x2f;
const NORINTSTS: usize = 0x30;
const NORINTSTSEN: usize = 0x34;
const NORINTSIGEN: usize = 0x38;
const CAPAB: usize = 0x40;
const ADMASYSADDR: usize = 0x58;

const CMD_INHIBIT: u32 = 1 << 0;
const DATA_INHIBIT: u32 = 1 << 1;
const CARD_PRESENT: u32 = 1 << 16;
const CMDCMP: u32 = 1 << 0;
const TRSCMP: u32 = 1 << 1;
const ERR: u32 = 1 << 15;
const CAPAB_ADMA2: u32 = 1 << 19;

// Transfer mode.
const TRNS_DMA: u32 = 1 << 0;
const TRNS_BLK_CNT_EN: u32 = 1 << 1;
const TRNS_ACMD12: u32 = 1 << 2;
const TRNS_READ: u32 = 1 << 4;
const TRNS_MULTI: u32 = 1 << 5;

/// Command register: response type and checks.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Resp {
    None,
    /// R2 (136 bits: CID, CSD).
    Long,
    /// R3 (OCR): no CRC, no index.
    Ocr,
    /// R1, R6, R7.
    Short,
    /// R1b.
    Busy,
}

impl Resp {
    fn bits(self) -> u32 {
        const CRC: u32 = 1 << 3;
        const INDEX: u32 = 1 << 4;
        match self {
            Resp::None => 0,
            Resp::Long => 1 | CRC,
            Resp::Ocr => 2,
            Resp::Short => 2 | CRC | INDEX,
            Resp::Busy => 3 | CRC | INDEX,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// No controller reset, no card, or the card never left its power-up.
    NoCard,
    /// The controller cannot do ADMA2.
    NoAdma,
    /// Command `.0` failed; `.1` = the error interrupt status (0: timed out here).
    Command(u8, u16),
    BadRequest,
    Busy,
}

#[derive(Clone, Copy)]
struct Req {
    id: u16,
    write: bool,
    lba: u64,
    len: usize,
    pages: [usize; MAX_IO / PAGE],
}

pub struct Sd {
    regs: usize,
    dma: usize,
    dma_pa: u64,
    g: &'static dyn Guard,
    table: usize,
    table_pa: u32,
    rca: u32,
    /// SDHC/SDXC: block addresses (SDSC: byte addresses).
    high_capacity: bool,
    /// Waiting requests, oldest at `head` (a ring of `waiting` of them); the running one.
    queue: [Option<Req>; QUEUE],
    head: usize,
    waiting: usize,
    running: Option<Req>,
    in_flight: u32,
    pub blocks: u64,
    pub block_size: u32,
    /// SD cards have no cache the host must flush.
    pub vwc: bool,
    model: [u8; 40],
}

impl Sd {
    /// Resets the controller, powers the card and identifies it, and makes the descriptor
    /// table (`dma` is the DMA region's address here, `dma_pa` its physical address).
    ///
    /// # Safety
    /// `regs` must map the controller's registers (read-only) and `dma` at least `RESERVED`
    /// bytes of physically contiguous memory at `dma_pa`, for as long as the value lives.
    pub unsafe fn new(
        regs: usize,
        dma: usize,
        dma_pa: u64,
        g: &'static dyn Guard,
    ) -> Result<Sd, Error> {
        let mut sd = Sd {
            regs,
            dma,
            dma_pa,
            g,
            table: 0,
            table_pa: 0,
            rca: 0,
            high_capacity: false,
            queue: [None; QUEUE],
            head: 0,
            waiting: 0,
            running: None,
            in_flight: 0,
            blocks: 0,
            block_size: BLOCK as u32,
            vwc: false,
            model: [b' '; 40],
        };
        if sd.read32(CAPAB) & CAPAB_ADMA2 == 0 {
            return Err(Error::NoAdma);
        }
        sd.g.write(SWRST, 1, 1);
        sd.wait(|s| s.read8(SWRST) & 1 == 0)?;
        if sd.read32(PRNSTS) & CARD_PRESENT == 0 {
            return Err(Error::NoCard);
        }
        // 3.3 V and power on; the internal clock, then the card's (QEMU does not divide it).
        sd.g.write(PWRCON, 1, 7 << 1 | 1);
        sd.g.write(CLKCON, 2, 0x80 << 8 | 1);
        sd.wait(|s| s.read16(CLKCON) & 2 != 0)?;
        sd.g.write(CLKCON, 2, 0x80 << 8 | 1 | 4);
        sd.g.write(TIMEOUTCON, 1, 0xe);
        // Every status latched; only transfer complete and errors interrupt.
        sd.g.write(NORINTSTSEN, 4, 0x03ff_00ff);
        sd.g.write(NORINTSIGEN, 4, 0x03ff << 16 | TRSCMP);
        sd.identify()?;
        // ADMA2 (32-bit) through the one table `dmaguard` keeps; its shadow is page 0.
        // SAFETY: the caller's contract: RESERVED bytes of DMA memory at `dma`.
        unsafe { core::ptr::write_bytes(dma as *mut u8, 0, PAGE) };
        sd.table = g.object(adma::ADMA_TABLE, adma::ENTRIES * 8, Some(TABLE_SHADOW));
        sd.table_pa = (g.control().1 + sd.table as u64) as u32;
        sd.g.write(HOSTCTL, 1, adma::ADMA2_32 as u32);
        Ok(sd)
    }

    /// The card's start (SD Physical Layer Simplified Specification 4.2): idle, interface
    /// condition, operating conditions until powered up, its identity and address, its size,
    /// selected, 512-byte blocks.
    fn identify(&mut self) -> Result<(), Error> {
        self.command(0, 0, Resp::None)?;
        let v2 = self
            .command(8, 0x1aa, Resp::Short)
            .is_ok_and(|r| r[0] & 0xfff == 0x1aa);
        let mut ocr = 0;
        for _ in 0..100_000 {
            self.command(55, 0, Resp::Short)?;
            ocr = self.command(41, if v2 { 0x40ff_8000 } else { 0x00ff_8000 }, Resp::Ocr)?[0];
            if ocr & 1 << 31 != 0 {
                break;
            }
        }
        if ocr & 1 << 31 == 0 {
            return Err(Error::NoCard);
        }
        self.high_capacity = ocr & 1 << 30 != 0;
        let cid = self.command(2, 0, Resp::Long)?;
        self.rca = self.command(3, 0, Resp::Short)?[0] >> 16;
        let csd = self.command(9, self.rca << 16, Resp::Long)?;
        self.blocks = csd_blocks(&csd);
        self.command(7, self.rca << 16, Resp::Busy)?;
        self.command(16, BLOCK as u32, Resp::Short)?;
        // "SD card " and the product name from the CID (bits 103:64, here 95:56).
        let cid = words(&cid);
        let name: [u8; 5] = core::array::from_fn(|k| (cid >> (88 - 8 * k)) as u8);
        self.model[..8].copy_from_slice(b"SD card ");
        for (m, &b) in self.model[8..13].iter_mut().zip(&name) {
            *m = if b.is_ascii_graphic() { b } else { b' ' };
        }
        Ok(())
    }

    pub fn model(&self) -> &str {
        core::str::from_utf8(&self.model).unwrap_or("?").trim_end()
    }

    pub fn in_flight(&self) -> u32 {
        self.in_flight
    }

    /// Queues a read or write of `len` bytes (whole blocks, at most `MAX_IO`) between block
    /// `lba` and the DMA pages at byte offsets `pages` (each page aligned, after `RESERVED`).
    /// Returns its id; it starts at a [`Sd::flush`], ends through [`Sd::complete`].
    pub fn submit(
        &mut self,
        write: bool,
        lba: u64,
        len: usize,
        pages: &[usize],
    ) -> Result<u16, Error> {
        if len == 0
            || len > MAX_IO
            || !len.is_multiple_of(BLOCK)
            || pages.len() != len.div_ceil(PAGE)
            || pages
                .iter()
                .any(|&p| !p.is_multiple_of(PAGE) || p < RESERVED)
            || lba + (len / BLOCK) as u64 > self.blocks
        {
            return Err(Error::BadRequest);
        }
        let id = (!self.in_flight).trailing_zeros() as usize;
        if id >= QUEUE || self.waiting == QUEUE {
            return Err(Error::Busy);
        }
        let mut r = Req {
            id: id as u16,
            write,
            lba,
            len,
            pages: [0; MAX_IO / PAGE],
        };
        r.pages[..pages.len()].copy_from_slice(pages);
        self.queue[(self.head + self.waiting) % QUEUE] = Some(r);
        self.waiting += 1;
        self.in_flight |= 1 << id;
        Ok(id as u16)
    }

    /// Starts the oldest waiting request if none runs.
    pub fn flush(&mut self) {
        if self.running.is_some() || self.waiting == 0 {
            return;
        }
        let r = self.queue[self.head].take().unwrap();
        self.head = (self.head + 1) % QUEUE;
        self.waiting -= 1;
        self.start(&r);
        self.running = Some(r);
    }

    /// One request: its pages in the table's shadow, shown through `dmaguard`; then the
    /// block size and count, the address, and the command with the transfer mode.
    fn start(&mut self, r: &Req) {
        let n = r.len.div_ceil(PAGE);
        for k in 0..n {
            let len = (r.len - k * PAGE).min(PAGE) as u64;
            let attr = (adma::VALID | adma::TRAN | if k + 1 == n { adma::END } else { 0 }) as u64;
            let pa = self.dma_pa + r.pages[k] as u64;
            let e = attr | len << 16 | pa << 32;
            // SAFETY: page 0 of the DMA region is the table's shadow (`RESERVED`).
            unsafe { core::ptr::write_volatile((self.dma + TABLE_SHADOW + k * 8) as *mut u64, e) };
        }
        self.g.sync(self.table, n as u16);
        // The controller's pointer stays past the last descriptor it read: back to the start.
        self.g.write(ADMASYSADDR, 4, self.table_pa);
        let blocks = (r.len / BLOCK) as u32;
        self.g.write(BLKSIZE, 4, blocks << 16 | BLOCK as u32);
        let addr = if self.high_capacity {
            r.lba
        } else {
            r.lba * BLOCK as u64
        };
        self.g.write(ARGUMENT, 4, addr as u32);
        let multi = blocks > 1;
        let cmd: u32 = match (r.write, multi) {
            (false, false) => 17,
            (false, true) => 18,
            (true, false) => 24,
            (true, true) => 25,
        };
        let mut mode = TRNS_DMA | TRNS_BLK_CNT_EN;
        if multi {
            mode |= TRNS_MULTI | TRNS_ACMD12;
        }
        if !r.write {
            mode |= TRNS_READ;
        }
        let command = cmd << 8 | 1 << 5 | Resp::Short.bits();
        self.g.write(TRNMOD, 4, command << 16 | mode);
    }

    /// On an interrupt: the running request, if the controller is done with it (call before
    /// acknowledging the interrupt). Returns how many finished (0 or 1).
    pub fn complete(&mut self, mut done: impl FnMut(u16, Result<(), Error>)) -> usize {
        let Some(r) = self.running else {
            // Not ours, or left over: clear what is latched.
            let s = self.read32(NORINTSTS);
            if s != 0 {
                self.g.write(NORINTSTS, 4, s);
            }
            return 0;
        };
        let s = self.read32(NORINTSTS);
        if s & (TRSCMP | ERR) == 0 {
            return 0;
        }
        self.g.write(NORINTSTS, 4, s);
        let result = if s & ERR != 0 {
            // Reset the command and data lines for the next one.
            self.g.write(SWRST, 1, 2 | 4);
            let _ = self.wait(|s| s.read8(SWRST) & 6 == 0);
            Err(Error::Command(
                if r.write { 25 } else { 18 },
                (s >> 16) as u16,
            ))
        } else {
            Ok(())
        };
        self.running = None;
        self.in_flight &= !(1 << r.id);
        done(r.id, result);
        1
    }

    /// Test builds (`dmatest`): a descriptor reading into `pa`, which `dmaguard` must refuse.
    pub fn attack(&mut self, pa: u64) {
        let e =
            (adma::VALID | adma::TRAN | adma::END) as u64 | 512 << 16 | (pa & 0xffff_ffff) << 32;
        // SAFETY: page 0 of the DMA region is the table's shadow.
        unsafe { core::ptr::write_volatile((self.dma + TABLE_SHADOW) as *mut u64, e) };
        self.g.sync(self.table, 1);
    }

    /// A command without data, waited for: its response (`RESPONSE`, four words).
    fn command(&mut self, index: u8, arg: u32, resp: Resp) -> Result<[u32; 4], Error> {
        let fail = |e: u16| Error::Command(index, e);
        let busy = CMD_INHIBIT | if resp == Resp::Busy { DATA_INHIBIT } else { 0 };
        self.wait(|s| s.read32(PRNSTS) & busy == 0)
            .map_err(|_| fail(0))?;
        self.g.write(ARGUMENT, 4, arg);
        self.g
            .write(TRNMOD, 4, ((index as u32) << 8 | resp.bits()) << 16);
        let want = CMDCMP | if resp == Resp::Busy { TRSCMP } else { 0 };
        let mut s = 0;
        self.wait(|me| {
            s = me.read32(NORINTSTS);
            s & ERR != 0 || s & want == want
        })
        .map_err(|_| fail(0))?;
        self.g.write(NORINTSTS, 4, s);
        if s & ERR != 0 {
            self.g.write(SWRST, 1, 2);
            let _ = self.wait(|s| s.read8(SWRST) & 2 == 0);
            return Err(fail((s >> 16) as u16));
        }
        Ok(core::array::from_fn(|k| self.read32(RESPONSE + 4 * k)))
    }

    /// Polls `done` (a bounded number of times: the controller answers in microseconds).
    fn wait(&mut self, mut done: impl FnMut(&Self) -> bool) -> Result<(), Error> {
        for _ in 0..10_000_000 {
            if done(self) {
                return Ok(());
            }
            core::hint::spin_loop();
        }
        Err(Error::NoCard)
    }

    fn read32(&self, reg: usize) -> u32 {
        // SAFETY: `new`'s contract: `regs` maps the controller's registers.
        unsafe { read_volatile((self.regs + reg) as *const u32) }
    }

    fn read16(&self, reg: usize) -> u16 {
        // SAFETY: as `read32`.
        unsafe { read_volatile((self.regs + reg) as *const u16) }
    }

    fn read8(&self, reg: usize) -> u8 {
        // SAFETY: as `read32`.
        unsafe { read_volatile((self.regs + reg) as *const u8) }
    }
}

/// A 136-bit response as the controller keeps it: bits 127:8 of the response in bits 119:0.
fn words(r: &[u32; 4]) -> u128 {
    r[0] as u128 | (r[1] as u128) << 32 | (r[2] as u128) << 64 | (r[3] as u128) << 96
}

/// The card's size in 512-byte blocks, from its CSD (version 1: SDSC; version 2: SDHC/SDXC).
pub fn csd_blocks(csd: &[u32; 4]) -> u64 {
    let w = words(csd);
    // CSD bit `b` is bit `b - 8` here.
    let bits = |hi: u32, lo: u32| ((w >> (lo - 8)) & ((1u128 << (hi - lo + 1)) - 1)) as u64;
    match bits(127, 126) {
        1 => (bits(69, 48) + 1) * 1024,
        _ => {
            let size = bits(73, 62) + 1;
            let mult = 1 << (bits(49, 47) + 2);
            let block_len = 1 << bits(83, 80);
            size * mult * block_len / BLOCK as u64
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A CSD in the controller's layout: CSD bit `b` at bit `b - 8`.
    fn csd(fields: &[(u32, u64)]) -> [u32; 4] {
        let mut w = 0u128;
        for &(lo, v) in fields {
            w |= (v as u128) << (lo - 8);
        }
        core::array::from_fn(|k| (w >> (32 * k)) as u32)
    }

    #[test]
    fn sizes() {
        // Version 2: (C_SIZE + 1) * 512 KiB; 1 GiB is C_SIZE 2047.
        assert_eq!(csd_blocks(&csd(&[(126, 1), (48, 2047)])), 2 << 20);
        // Version 1: (C_SIZE + 1) * 2^(MULT + 2) * 2^READ_BL_LEN bytes, here 1 GiB.
        let v1 = csd(&[(80, 9), (62, 4095), (47, 7)]);
        assert_eq!(csd_blocks(&v1), 4096 * 512 * 512 / 512);
    }
}
