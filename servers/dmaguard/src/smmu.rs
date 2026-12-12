//! ADR-59: the SMMUv3 in front of the PCIe devices, where the machine has one
//! (QEMU's `iommu=smmuv3`). Stage 2 only: the device of each window (its StreamID, which
//! `sysinit` writes when the driver takes it) gets an identity map of exactly its driver's
//! control and data zones (`dmacheck::smmu`), every other StreamID is aborted, and so is all
//! DMA while the SMMU is off. `dmaguard`'s own checks stay: two layers, and VirtualBox has no
//! SMMU.

use core::sync::atomic::Ordering::{Acquire, Relaxed};

use abi::dmaguard as g;
use dmacheck::{Denied, Range, smmu};

use crate::{Refused, table};

// Registers (SMMUv3 architecture); the event queue's indexes are in the second 64 KiB page.
const IDR0: usize = 0x0;
const CR0: usize = 0x20;
const CR0ACK: usize = 0x24;
const CR1: usize = 0x28;
const CR2: usize = 0x2c;
const GBPA: usize = 0x44;
const STRTAB_BASE: usize = 0x80;
const STRTAB_BASE_CFG: usize = 0x88;
const CMDQ_BASE: usize = 0x90;
const CMDQ_PROD: usize = 0x98;
const CMDQ_CONS: usize = 0x9c;
const EVTQ_BASE: usize = 0xa0;
const EVTQ_PROD: usize = 0x1_00a8;
const EVTQ_CONS: usize = 0x1_00ac;

const SMMUEN: u32 = 1;
const EVTQEN: u32 = 1 << 2;
const CMDQEN: u32 = 1 << 3;
const GBPA_UPDATE: u32 = 1 << 31;
const GBPA_ABORT: u32 = 1 << 20;
/// `IDR0.S2P`: stage 2 translation.
const S2P: u32 = 1;
/// Read-allocate (tables, command queue), write-allocate (event queue).
const RA: u64 = 1 << 62;

/// Bus 0 only: 256 StreamIDs, 64 bytes each.
const STREAMS_LOG2: u32 = 8;
const STE: usize = 64;
const QUEUE_LOG2: u32 = 5;
const CMD: usize = 16;
const EVT: usize = 32;
/// Where the queues and the windows' tables are in the memory `sysinit` gave (the stream
/// table takes the first 8 pages, aligned to its 16 KiB inside them).
const CMDQ_PAGE: usize = 8;
const EVTQ_PAGE: usize = 9;
const TABLES_PAGE: usize = 10;

const CFGI_STE: u64 = 0x03;
/// With range 31: every StreamID (the architecture's `CFGI_ALL`).
const CFGI_STE_RANGE: u64 = 0x04;
const TLBI_S12_VMALL: u64 = 0x28;
const TLBI_NSNH_ALL: u64 = 0x30;
const CMD_SYNC: u64 = 0x46;

/// A valid STE that aborts every access; one that translates at stage 2.
const STE_ABORT: u64 = 1;
const STE_S2: u64 = 1 | 0b110 << 1;
/// `VTCR` for `dmacheck::smmu`'s tables: 39-bit input (`T0SZ` 25), start at level 1, write-back
/// inner-shareable walks, 4 KiB granule, 40-bit output.
const VTCR: u64 = (64 - smmu::IPA_BITS as u64) | 1 << 6 | 1 << 8 | 1 << 10 | 3 << 12 | 0b010 << 16;
// In the STE's third word: VTCR at bit 32, then `S2AA64` (51) and `S2R` (58).
const S2AA64: u64 = 1 << 51;
/// Record stage-2 faults in the event queue.
const S2R: u64 = 1 << 58;
/// `F_TRANSLATION` and the other stage-2 faults in an event record's type.
const EVENT_FAULTS: core::ops::RangeInclusive<u64> = 0x10..=0x13;

fn reg(off: usize) -> usize {
    g::SMMU_REGS_AT + off
}

fn read32(off: usize) -> u32 {
    // SAFETY: sysinit maps the SMMU's two register pages there (device memory).
    unsafe { core::ptr::read_volatile(reg(off) as *const u32) }
}

fn write32(off: usize, v: u32) {
    // SAFETY: as `read32`.
    unsafe { core::ptr::write_volatile(reg(off) as *mut u32, v) }
}

fn write64(off: usize, v: u64) {
    // SAFETY: as `read32`; 64-bit registers are 8-byte aligned.
    unsafe { core::ptr::write_volatile(reg(off) as *mut u64, v) }
}

/// Waits (bounded) until `done`; the SMMU acknowledges in microseconds.
fn wait(done: impl Fn() -> bool) -> bool {
    (0..1_000_000).any(|_| done())
}

/// What a window's entry was made from: remade when any of it changes.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Installed {
    stream: u64,
    generation: u64,
    control: Range,
    data: Range,
}

pub struct Smmu {
    pa: u64,
    /// The stream table's offset in the memory (aligned to its size).
    st: usize,
    cmd_prod: u32,
    evt_cons: u32,
    installed: [Option<Installed>; g::DRIVERS],
}

impl Smmu {
    fn va(&self, off: usize) -> usize {
        g::SMMU_MEM_AT + off
    }

    fn page_pa(&self, page: usize) -> u64 {
        self.pa + (page * abi::PAGE) as u64
    }

    /// Sets the SMMU up from scratch, every StreamID aborted (also a restarted `dmaguard`'s:
    /// the drivers of the last start again). `None` without an SMMU, or when it would not
    /// start: DMA then stays blocked (`GBPA.ABORT`) and `Reports::smmu` says so.
    pub fn start() -> Option<Smmu> {
        let t = table();
        if t.smmu_pages.load(Acquire) < g::SMMU_PAGES as u64 {
            return None;
        }
        let pa = t.smmu_pa.load(Relaxed);
        let st_bytes = STE << STREAMS_LOG2;
        let mut s = Smmu {
            pa,
            st: (pa.next_multiple_of(st_bytes as u64) - pa) as usize,
            cmd_prod: 0,
            evt_cons: 0,
            installed: [None; g::DRIVERS],
        };
        let on = s.enable();
        crate::smmu_state(if on { g::SMMU_ON } else { g::SMMU_FAILED });
        on.then_some(s)
    }

    fn enable(&mut self) -> bool {
        // While off (now, or if this process dies), no DMA reaches memory.
        write32(GBPA, GBPA_UPDATE | GBPA_ABORT);
        if !wait(|| read32(GBPA) & GBPA_UPDATE == 0) {
            return false;
        }
        write32(CR0, 0);
        if !wait(|| read32(CR0ACK) == 0) || read32(IDR0) & S2P == 0 {
            return false;
        }
        for k in 0..TABLES_PAGE {
            // SAFETY: the memory sysinit mapped at SMMU_MEM_AT, read-write, SMMU_PAGES pages.
            unsafe { core::ptr::write_bytes(self.va(k * abi::PAGE) as *mut u8, 0, abi::PAGE) };
        }
        for sid in 0..1 << STREAMS_LOG2 {
            self.ste_word(sid, 0, STE_ABORT);
        }
        libos::dma::to_device(self.va(0), TABLES_PAGE * abi::PAGE);
        write64(STRTAB_BASE, RA | (self.pa + self.st as u64));
        write32(STRTAB_BASE_CFG, STREAMS_LOG2);
        write64(CMDQ_BASE, RA | self.page_pa(CMDQ_PAGE) | QUEUE_LOG2 as u64);
        write32(CMDQ_PROD, 0);
        write32(CMDQ_CONS, 0);
        write64(EVTQ_BASE, RA | self.page_pa(EVTQ_PAGE) | QUEUE_LOG2 as u64);
        write32(EVTQ_PROD, 0);
        write32(EVTQ_CONS, 0);
        // Tables and queues: write-back cacheable, inner shareable.
        write32(CR1, 3 << 10 | 1 << 8 | 1 << 6 | 3 << 4 | 1 << 2 | 1);
        // Record events of StreamIDs out of the table too.
        write32(CR2, 1 << 1);
        write32(CR0, CMDQEN | EVTQEN);
        if !wait(|| read32(CR0ACK) == CMDQEN | EVTQEN) {
            return false;
        }
        // Every StreamID's configuration (range 31: all).
        self.command(CFGI_STE_RANGE, 31);
        self.command(TLBI_NSNH_ALL, 0);
        if !self.sync() {
            return false;
        }
        write32(CR0, CMDQEN | EVTQEN | SMMUEN);
        wait(|| read32(CR0ACK) & SMMUEN != 0)
    }

    /// Word `w` of StreamID `sid`'s table entry.
    fn ste_word(&self, sid: usize, w: usize, value: u64) {
        let at = self.va(self.st + sid * STE + w * 8);
        // SAFETY: inside the stream table (sid < 256), in the memory mapped at SMMU_MEM_AT.
        unsafe { core::ptr::write_volatile(at as *mut u64, value) };
    }

    /// Queues a command: opcode and the rest of its first word, and its second word.
    fn command(&mut self, word0: u64, word1: u64) {
        let size = 1 << QUEUE_LOG2;
        let at = self.va(CMDQ_PAGE * abi::PAGE + (self.cmd_prod as usize % size) * CMD);
        // SAFETY: inside the command queue's page.
        unsafe {
            core::ptr::write_volatile(at as *mut u64, word0);
            core::ptr::write_volatile((at + 8) as *mut u64, word1);
        }
        libos::dma::to_device(at, CMD);
        // The index and its wrap bit.
        self.cmd_prod = (self.cmd_prod + 1) % (2 * size as u32);
        write32(CMDQ_PROD, self.cmd_prod);
    }

    /// A `CMD_SYNC`, then waits until the SMMU consumed every command; false on an error.
    fn sync(&mut self) -> bool {
        self.command(CMD_SYNC, 0);
        let prod = self.cmd_prod;
        wait(|| read32(CMDQ_CONS) & 0x3f == prod) && read32(CMDQ_CONS) >> 24 & 0x7f == 0
    }

    /// StreamID `sid` aborts again, its translations forgotten.
    fn abort(&mut self, sid: u64, vmid: u64) {
        self.ste_word(sid as usize, 0, STE_ABORT);
        libos::dma::to_device(self.va(self.st + sid as usize * STE), STE);
        self.command(CFGI_STE, sid << 32);
        self.command(TLBI_S12_VMALL, vmid << 32);
        self.sync();
    }

    /// Window `i`'s entry as the table says it should be (at each request of its driver, before
    /// anything reaches its device): made, remade or removed.
    pub fn install(&mut self, i: usize, generation: u64) -> Result<(), Refused> {
        let w = &table().windows[i];
        let want = Installed {
            stream: w.stream.load(Acquire),
            generation,
            control: Range {
                start: w.control_pa.load(Relaxed),
                len: w.control_len.load(Relaxed),
            },
            data: Range {
                start: w.data_pa.load(Relaxed),
                len: w.data_len.load(Acquire),
            },
        };
        if self.installed[i] == Some(want) {
            return Ok(());
        }
        self.remove(i);
        if want.stream == 0 {
            return Ok(());
        }
        let sid = want.stream - 1;
        if sid >> STREAMS_LOG2 != 0 {
            return Err(Refused(Denied::Iommu, sid));
        }
        let first = TABLES_PAGE + i * g::SMMU_TABLES;
        // SAFETY: window i's SMMU_TABLES pages of the memory at SMMU_MEM_AT, used only here.
        let tables = unsafe {
            core::slice::from_raw_parts_mut(
                self.va(first * abi::PAGE) as *mut [u64; smmu::ENTRIES],
                g::SMMU_TABLES,
            )
        };
        smmu::build(&[want.control, want.data], tables, self.page_pa(first))
            .ok_or(Refused(Denied::Iommu, want.data.len))?;
        libos::dma::to_device(self.va(first * abi::PAGE), g::SMMU_TABLES * abi::PAGE);
        let vmid = i as u64 + 1;
        let s = sid as usize;
        self.ste_word(s, 1, 0);
        self.ste_word(s, 2, vmid | VTCR << 32 | S2AA64 | S2R);
        self.ste_word(s, 3, self.page_pa(first));
        self.ste_word(s, 0, STE_S2);
        libos::dma::to_device(self.va(self.st + s * STE), STE);
        self.command(CFGI_STE, sid << 32);
        self.command(TLBI_S12_VMALL, vmid << 32);
        if !self.sync() {
            return Err(Refused(Denied::Iommu, sid));
        }
        self.installed[i] = Some(want);
        Ok(())
    }

    /// Window `i`'s device can no longer reach memory (its driver ended: `DROP`).
    pub fn remove(&mut self, i: usize) {
        if let Some(old) = self.installed[i].take() {
            self.abort(old.stream - 1, i as u64 + 1);
        }
    }

    /// Faults the SMMU recorded: (window, address) of the first of each window's device (a
    /// device's one bad transfer faults on each of its writes).
    pub fn faults(&mut self, mut report: impl FnMut(usize, u64)) {
        let mut said = 0u32;
        let size = 1 << QUEUE_LOG2;
        let prod = read32(EVTQ_PROD) & (2 * size as u32 - 1);
        while self.evt_cons != prod {
            let at = self.va(EVTQ_PAGE * abi::PAGE + (self.evt_cons as usize % size) * EVT);
            libos::dma::from_device(at, EVT);
            // SAFETY: inside the event queue's page.
            let (w0, addr) = unsafe {
                (
                    core::ptr::read_volatile(at as *const u64),
                    core::ptr::read_volatile((at + 16) as *const u64),
                )
            };
            let sid = w0 >> 32;
            if EVENT_FAULTS.contains(&(w0 & 0xff))
                && let Some(i) = self
                    .installed
                    .iter()
                    .position(|w| w.is_some_and(|w| w.stream == sid + 1))
                && said & 1 << i == 0
            {
                said |= 1 << i;
                report(i, addr);
            }
            self.evt_cons = (self.evt_cons + 1) % (2 * size as u32);
            write32(EVTQ_CONS, self.evt_cons);
        }
    }
}
