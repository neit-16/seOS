//! NVMe: one admin queue pair and one I/O queue pair, in a DMA region the caller
//! owns; commands of up to 64 KiB through a PRP list; completions by interrupt (INTx, vector 0).
//! No allocation. The caller places data buffers in the DMA region after [`RESERVED`].
//!
//! ADR-51: the controller goes through `dmaguard` ([`Guard`]). Its registers are
//! read here, written there. Submission queues and PRP lists are written as shadows in the DMA
//! region and shown to the controller by `Guard::sync`; completion queues and identify data
//! are control objects read in place.
#![no_std]

use core::ptr::{read_volatile, write_volatile};

/// Entries per queue; at most `QUEUE - 1` commands are in flight.
pub const QUEUE: usize = 32;
pub const PAGE: usize = 4096;
pub const MAX_IO: usize = 64 << 10;
/// Bytes at the start of the DMA region the driver uses (the shadows of its submission queues
/// and PRP lists; the pages that held its completion queues and identify data
/// stay unused).
pub const RESERVED: usize = 6 * PAGE;

const ADMIN_SQ: usize = 0;
const IO_SQ: usize = 3 * PAGE;
/// One 128-byte PRP list per command id (15 entries cover 64 KiB).
const PRP_LISTS: usize = 5 * PAGE;

/// How the driver reaches the controller through `dmaguard` (ADR-51).
pub trait Guard {
    /// Writes 4 bytes of `value` to controller register `reg` (BAR 0).
    fn write(&self, reg: usize, value: u32);
    /// A control object of `kind` (`dmacheck::nvme`) and `bytes`, with the driver's shadow of
    /// it at DMA region offset `shadow`, if any: its offset in the control zone.
    fn object(&self, kind: u8, bytes: usize, shadow: Option<usize>) -> usize;
    /// Shows the submission queue whose object is at control offset `sq` to the controller,
    /// up to `tail`, and rings its doorbell.
    fn sync(&self, sq: usize, tail: u16);
    /// The control zone: where it is mapped here (read-only), its physical address.
    fn control(&self) -> (usize, u64);
    /// The caches around DMA (ADR-58): before the controller reads `[va, va + len)` here.
    fn clean(&self, va: usize, len: usize);
    /// Before the controller writes `[va, va + len)`, and before reading what it wrote.
    fn clean_invalidate(&self, va: usize, len: usize);
}

use dmacheck::nvme as kind;

// Controller registers.
const CAP: usize = 0x00;
const INTMS: usize = 0x0c;
const INTMC: usize = 0x10;
const CC: usize = 0x14;
const CSTS: usize = 0x1c;
const AQA: usize = 0x24;
const ASQ: usize = 0x28;
const ACQ: usize = 0x30;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The controller never became ready (or failed, `CSTS.CFS`).
    NotReady,
    /// A command failed with this NVMe status code.
    Command(u16),
    /// All command ids are in flight.
    Busy,
    /// More than `MAX_IO` bytes, not a whole number of blocks, or past the end of the disk.
    BadRequest,
    NoNamespace,
}

struct Queue {
    /// The submission queue's shadow (DMA offset) and object (control offset); the completion
    /// queue's object.
    sq: usize,
    sq_obj: usize,
    cq: usize,
    id: u16,
    /// The tail last shown to the controller.
    shown: u16,
    tail: u16,
    head: u16,
    phase: bool,
}

pub struct Nvme {
    regs: usize,
    dma: usize,
    dma_pa: u64,
    g: &'static dyn Guard,
    control: usize,
    control_pa: u64,
    /// Control offsets of the identify page and the PRP lists.
    identify: usize,
    lists: usize,
    stride: usize,
    admin: Queue,
    io: Queue,
    /// Command ids in flight (bit = id).
    in_flight: u32,
    pub blocks: u64,
    pub block_size: u32,
    /// the controller has a volatile write cache (Identify VWC bit 0): a write is
    /// durable only after a Flush.
    pub vwc: bool,
    model: [u8; 40],
}

fn barrier() {
    // SAFETY: a barrier only; orders queue writes (normal memory) before doorbell writes.
    unsafe { core::arch::asm!("dsb sy") };
}

impl Nvme {
    /// Resets the controller, sets up the queues in the DMA region (`dma` is its address in
    /// this process, `dma_pa` its physical address) and identifies namespace 1.
    ///
    /// # Safety
    /// `regs` must map the controller's BAR 0 (read-only) and `dma` at least `RESERVED` bytes
    /// of physically contiguous memory at `dma_pa`, both for as long as the value lives; `g`'s
    /// control zone stays mapped as long too.
    pub unsafe fn new(
        regs: usize,
        dma: usize,
        dma_pa: u64,
        g: &'static dyn Guard,
    ) -> Result<Nvme, Error> {
        let mut n = Self::at(regs, dma, dma_pa, g);
        let cap = n.read64(CAP);
        n.stride = 2 + ((cap >> 32) & 0xf) as usize;
        // Disable, wait for not ready, program the admin queues, enable, wait for ready.
        n.write32(CC, 0);
        n.wait_ready(false)?;
        // SAFETY: the caller's contract: RESERVED bytes of DMA memory at `dma`.
        unsafe { core::ptr::write_bytes(dma as *mut u8, 0, RESERVED) };
        n.admin.sq_obj = g.object(kind::SQ, QUEUE * 64, Some(ADMIN_SQ));
        n.admin.cq = g.object(kind::CQ, QUEUE * 16, None);
        n.identify = g.object(kind::IDENTIFY, PAGE, None);
        n.io.sq_obj = g.object(kind::SQ, QUEUE * 64, Some(IO_SQ));
        n.io.cq = g.object(kind::CQ, QUEUE * 16, None);
        n.lists = g.object(kind::PRP_LISTS, PAGE, Some(PRP_LISTS));
        n.write32(AQA, ((QUEUE - 1) << 16 | (QUEUE - 1)) as u32);
        n.write64(ASQ, n.control_pa + n.admin.sq_obj as u64);
        n.write64(ACQ, n.control_pa + n.admin.cq as u64);
        // IOCQES 4 (16-byte entries), IOSQES 6 (64-byte), MPS 0 (4 KiB), CSS 0 (NVM), EN.
        n.write32(CC, 4 << 20 | 6 << 16 | 1);
        n.wait_ready(true)?;
        // No interrupts while identifying: the admin completions are polled.
        n.write32(INTMS, 1);

        // Identify controller (CNS 1): the model name.
        let mut cmd = [0u32; 16];
        cmd[0] = 0x06;
        let identify = n.control_pa + n.identify as u64;
        cmd[6] = identify as u32;
        cmd[7] = (identify >> 32) as u32;
        cmd[10] = 1;
        n.admin(cmd)?;
        n.g.clean_invalidate(n.control + n.identify, PAGE);
        for i in 0..n.model.len() {
            n.model[i] = n.ctl_read8(n.identify + 24 + i);
        }
        n.vwc = n.ctl_read8(n.identify + 525) & 1 != 0;
        // Identify namespace 1 (CNS 0): size and block size.
        cmd[1] = 1;
        cmd[10] = 0;
        n.admin(cmd)?;
        n.g.clean_invalidate(n.control + n.identify, PAGE);
        let mut nsze = [0u8; 8];
        for (i, b) in nsze.iter_mut().enumerate() {
            *b = n.ctl_read8(n.identify + i);
        }
        n.blocks = u64::from_le_bytes(nsze);
        let flbas = (n.ctl_read8(n.identify + 26) & 0xf) as usize;
        let lbads = n.ctl_read8(n.identify + 128 + 4 * flbas + 2);
        if n.blocks == 0 || lbads < 9 {
            return Err(Error::NoNamespace);
        }
        n.block_size = 1 << lbads;

        // One I/O completion queue (interrupts on, vector 0) and one submission queue.
        let mut cmd = [0u32; 16];
        cmd[0] = 0x05;
        let io_cq = n.control_pa + n.io.cq as u64;
        cmd[6] = io_cq as u32;
        cmd[7] = (io_cq >> 32) as u32;
        cmd[10] = ((QUEUE - 1) << 16 | 1) as u32;
        cmd[11] = 0b11; // interrupts enabled, physically contiguous
        n.admin(cmd)?;
        let mut cmd = [0u32; 16];
        cmd[0] = 0x01;
        let io_sq = n.control_pa + n.io.sq_obj as u64;
        cmd[6] = io_sq as u32;
        cmd[7] = (io_sq >> 32) as u32;
        cmd[10] = ((QUEUE - 1) << 16 | 1) as u32;
        cmd[11] = 1 << 16 | 1; // completion queue 1, physically contiguous
        n.admin(cmd)?;
        n.write32(INTMC, 1);
        Ok(n)
    }

    fn at(regs: usize, dma: usize, dma_pa: u64, g: &'static dyn Guard) -> Nvme {
        let (control, control_pa) = g.control();
        Nvme {
            regs,
            dma,
            dma_pa,
            g,
            control,
            control_pa,
            identify: 0,
            lists: 0,
            stride: 0,
            admin: Queue {
                sq: ADMIN_SQ,
                sq_obj: 0,
                cq: 0,
                id: 0,
                shown: 0,
                tail: 0,
                head: 0,
                phase: true,
            },
            io: Queue {
                sq: IO_SQ,
                sq_obj: 0,
                cq: 0,
                id: 1,
                shown: 0,
                tail: 0,
                head: 0,
                phase: true,
            },
            in_flight: 0,
            blocks: 0,
            block_size: 0,
            vwc: false,
            model: [b' '; 40],
        }
    }

    pub fn model(&self) -> &str {
        core::str::from_utf8(&self.model).unwrap_or("?").trim_end()
    }

    pub fn in_flight(&self) -> u32 {
        self.in_flight
    }

    /// Queues a read or write of `len` bytes (a whole number of blocks, at most `MAX_IO`)
    /// between block `lba` and the DMA pages at byte offsets `pages` (each page aligned, after
    /// `RESERVED`; they need not be adjacent: one PRP entry per page). Returns the command id;
    /// the completion comes through [`Nvme::complete`]. The controller sees it at the next
    /// [`Nvme::flush`].
    pub fn submit(
        &mut self,
        write: bool,
        lba: u64,
        len: usize,
        pages: &[usize],
    ) -> Result<u16, Error> {
        let bs = self.block_size as usize;
        if len == 0
            || len > MAX_IO
            || !len.is_multiple_of(bs)
            || pages.len() != len.div_ceil(PAGE)
            || pages
                .iter()
                .any(|&p| !p.is_multiple_of(PAGE) || p < RESERVED)
        {
            return Err(Error::BadRequest);
        }
        if lba + (len / bs) as u64 > self.blocks {
            return Err(Error::BadRequest);
        }
        // A ring of QUEUE entries holds at most QUEUE - 1 commands.
        let id = (!self.in_flight).trailing_zeros() as usize;
        if id >= QUEUE - 1 {
            return Err(Error::Busy);
        }
        let pa = |i: usize| self.dma_pa + pages[i] as u64;
        let prp2 = match pages.len() {
            1 => 0,
            2 => pa(1),
            n => {
                let list = PRP_LISTS + id * 128;
                for i in 1..n {
                    self.dma_write64(list + (i - 1) * 8, pa(i));
                }
                self.control_pa + (self.lists + id * 128) as u64
            }
        };
        let pa = pa(0);
        let mut cmd = [0u32; 16];
        cmd[0] = if write { 0x01 } else { 0x02 } | (id as u32) << 16;
        cmd[1] = 1;
        cmd[6] = pa as u32;
        cmd[7] = (pa >> 32) as u32;
        cmd[8] = prp2 as u32;
        cmd[9] = (prp2 >> 32) as u32;
        cmd[10] = lba as u32;
        cmd[11] = (lba >> 32) as u32;
        cmd[12] = (len / bs - 1) as u32;
        self.in_flight |= 1 << id;
        self.push(true, cmd);
        Ok(id as u16)
    }

    /// queues a Flush (namespace 1): the writes completed before it are durable
    /// when it completes. Returns the command id, as [`Nvme::submit`].
    pub fn submit_flush(&mut self) -> Result<u16, Error> {
        let id = (!self.in_flight).trailing_zeros() as usize;
        if id >= QUEUE - 1 {
            return Err(Error::Busy);
        }
        let mut cmd = [0u32; 16];
        cmd[0] = (id as u32) << 16;
        cmd[1] = 1;
        self.in_flight |= 1 << id;
        self.push(true, cmd);
        Ok(id as u16)
    }

    /// Takes the finished I/O commands: `done(id, result)` for each. Call when the interrupt
    /// fires (and acknowledge the interrupt afterwards). Returns how many finished.
    pub fn complete(&mut self, mut done: impl FnMut(u16, Result<(), Error>)) -> usize {
        let mut n = 0;
        // one head doorbell for all of them (each is an IPC to dmaguard).
        while let Some((id, status)) = self.pop(true, false) {
            self.in_flight &= !(1 << id);
            done(
                id,
                if status == 0 {
                    Ok(())
                } else {
                    Err(Error::Command(status))
                },
            );
            n += 1;
        }
        if n > 0 {
            self.doorbell(self.io.id, self.io.head);
        }
        n
    }

    /// Test builds (the "bad driver"): a one-block read into physical address
    /// `pa` (outside the DMA region), shown to the controller through `dmaguard`, which
    /// refuses it; this process is ended.
    pub fn attack(&mut self, pa: u64) {
        let mut cmd = [0u32; 16];
        cmd[0] = 0x02 | ((QUEUE - 2) as u32) << 16;
        cmd[1] = 1;
        (cmd[6], cmd[7]) = (pa as u32, (pa >> 32) as u32);
        self.push(true, cmd);
        self.flush();
    }

    /// Shows the I/O commands queued since the last flush to the controller (one `SYNC` for
    /// all of them). Call after a batch of [`Nvme::submit`].
    pub fn flush(&mut self) {
        if self.io.tail != self.io.shown {
            self.io.shown = self.io.tail;
            self.g.sync(self.io.sq_obj, self.io.tail);
        }
    }

    /// Runs one admin command to completion (polled).
    fn admin(&mut self, cmd: [u32; 16]) -> Result<(), Error> {
        self.push(false, cmd);
        let (sq, tail) = (self.admin.sq_obj, self.admin.tail);
        self.admin.shown = tail;
        self.g.sync(sq, tail);
        for _ in 0..50_000_000 {
            if let Some((_, status)) = self.pop(false, true) {
                return if status == 0 {
                    Ok(())
                } else {
                    Err(Error::Command(status))
                };
            }
        }
        Err(Error::NotReady)
    }

    /// Writes a command at the submission queue's tail (its shadow); `flush` (I/O) or `admin`
    /// shows it to the controller.
    fn push(&mut self, io: bool, cmd: [u32; 16]) {
        let q = if io { &mut self.io } else { &mut self.admin };
        let at = q.sq + q.tail as usize * 64;
        for (i, w) in cmd.iter().enumerate() {
            // SAFETY: inside the DMA region (`new`'s contract).
            unsafe { write_volatile((self.dma + at + i * 4) as *mut u32, *w) };
        }
        q.tail = (q.tail + 1) % QUEUE as u16;
        barrier();
    }

    /// Takes the completion at the queue's head, if the controller has written one; `ring`:
    /// its head doorbell at once (else the caller rings it).
    fn pop(&mut self, io: bool, ring: bool) -> Option<(u16, u16)> {
        let q = if io { &mut self.io } else { &mut self.admin };
        let at = q.cq + q.head as usize * 16;
        self.g.clean_invalidate(self.control + at, 16);
        // SAFETY: inside the completion queue (control zone, mapped read-only); dword 3 holds
        // phase, command id and status.
        let dw3 = unsafe { read_volatile((self.control + at + 12) as *const u32) };
        if (dw3 >> 16) & 1 != q.phase as u32 {
            return None;
        }
        let (id, status) = ((dw3 & 0xffff) as u16, (dw3 >> 17) as u16);
        q.head = (q.head + 1) % QUEUE as u16;
        if q.head == 0 {
            q.phase = !q.phase;
        }
        let (qid, head) = (q.id, q.head);
        if ring {
            self.doorbell(qid, head);
        }
        Some((id, status))
    }

    /// A completion queue's head doorbell (submission tails are `Guard::sync`'s).
    fn doorbell(&self, qid: u16, value: u16) {
        let off = 0x1000 + ((2 * qid as usize + 1) << self.stride);
        self.write32(off, value as u32);
    }

    fn wait_ready(&self, ready: bool) -> Result<(), Error> {
        for _ in 0..50_000_000 {
            let csts = self.read32(CSTS);
            if csts & 2 != 0 {
                return Err(Error::NotReady); // fatal status
            }
            if (csts & 1 != 0) == ready {
                return Ok(());
            }
        }
        Err(Error::NotReady)
    }

    fn read32(&self, reg: usize) -> u32 {
        // SAFETY: `new`'s contract: `regs` maps the controller's registers.
        unsafe { read_volatile((self.regs + reg) as *const u32) }
    }

    fn read64(&self, reg: usize) -> u64 {
        self.read32(reg) as u64 | (self.read32(reg + 4) as u64) << 32
    }

    fn write32(&self, reg: usize, v: u32) {
        self.g.write(reg, v);
    }

    fn write64(&self, reg: usize, v: u64) {
        self.write32(reg, v as u32);
        self.write32(reg + 4, (v >> 32) as u32);
    }

    fn ctl_read8(&self, off: usize) -> u8 {
        // SAFETY: inside the control zone (identify data), mapped read-only.
        unsafe { read_volatile((self.control + off) as *const u8) }
    }

    fn dma_write64(&self, off: usize, v: u64) {
        // SAFETY: inside the DMA region; PRP lists are 8-byte aligned.
        unsafe { write_volatile((self.dma + off) as *mut u64, v) }
    }
}
