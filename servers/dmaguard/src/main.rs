//! `dmaguard` (ADR-51): the one process that programs DMA. Drivers map their
//! device's registers read-only and ask here for every write that can start or aim DMA: a
//! register write (`REG`), a PCI configuration write (`CONFIG`), the structures the device
//! reads addresses from (`OBJECT`, in the driver's control zone, which the driver cannot
//! write), and their entries (`SYNC`: copied from the driver's shadow once, checked with
//! `dmacheck`, then shown to the device). A refused request is reported to `init`, which kills
//! the driver.
//!
//! `init` describes each driver in a `Window` of the `Table` and maps the driver's zones and
//! registers into this process's window for it. `dmaguard` never prints: its console would be
//! `ui`, which may be a client waiting here.
#![no_std]
#![no_main]

extern crate alloc;

mod e1000;
mod nvme;
mod ramfb;
mod sdhci;
mod smmu;
mod virtio;
mod xhci;

use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};

use abi::dmaguard::{self as g, Reports, Table};
use alloc::vec::Vec;
use dmacheck::{Denied, Object, Range, Zones};
use libos::sel4::{seL4_IPCBuffer, seL4_Word};
use server::{Ctx, Handler, Op, Reply, Request, Response, Status};

libos::entry!(main);

fn ipc() -> &'static mut seL4_IPCBuffer {
    // SAFETY: init maps the IPC buffer there; dmaguard is single-threaded.
    unsafe { &mut *(abi::IPC_BUFFER as *mut seL4_IPCBuffer) }
}

fn table() -> &'static Table {
    // SAFETY: init maps its table there (read-only) before starting dmaguard; all atomics.
    unsafe { &*(g::TABLE_AT as *const Table) }
}

fn reports() -> &'static Reports {
    // SAFETY: init maps the page there; all atomics.
    unsafe { &*(g::REPORTS_AT as *const Reports) }
}

/// Where window `i` is in this process.
pub fn window(i: usize) -> usize {
    g::WINDOWS + i * g::WINDOW
}

/// What `dmaguard` keeps of one driver.
#[derive(Default)]
pub struct Slot {
    generation: u64,
    /// Control objects made so far, and the next free byte of the control zone.
    objects: Vec<Object>,
    next: usize,
    /// Objects the driver keeps a shadow of: physical address, shadow's offset in the data zone.
    shadows: Vec<(u64, u64)>,
    /// Control zone pages written here since the last request ended (bit `k`: page `k`; the
    /// zone is at most 64 pages): cleaned before the reply (ADR-58).
    dirty: u64,
    /// Class state.
    pub virtio: virtio::State,
    pub e1000: e1000::State,
    pub nvme: nvme::State,
    pub xhci: xhci::State,
    pub sdhci: sdhci::State,
}

impl Slot {
    pub fn data(&self, i: usize) -> Range {
        let w = &table().windows[i];
        Range {
            start: w.data_pa.load(Relaxed),
            len: w.data_len.load(Relaxed),
        }
    }

    pub fn zones(&self, i: usize) -> Zones<'_> {
        Zones {
            data: self.data(i),
            objects: &self.objects,
        }
    }

    /// The shadow of the object at `pa`, if the driver keeps one.
    pub fn shadow_of(&self, pa: u64) -> Option<u64> {
        self.shadows.iter().find(|s| s.0 == pa).map(|s| s.1)
    }

    /// The object that starts at control-zone offset `off`.
    /// Control zone bytes `[off, off + len)` were written: cleaned when the request ends.
    pub fn touch(&mut self, off: u64, len: u64) {
        let (first, last) = (
            off / abi::PAGE as u64,
            (off + len.max(1) - 1) / abi::PAGE as u64,
        );
        for k in first..=last.min(63) {
            self.dirty |= 1 << k;
        }
    }

    /// Cleans the pages written (ADR-58): what the device reads next is in memory.
    fn clean(&mut self, i: usize) {
        while self.dirty != 0 {
            let k = self.dirty.trailing_zeros() as usize;
            self.dirty &= self.dirty - 1;
            libos::dma::to_device(window(i) + g::W_CONTROL + k * abi::PAGE, abi::PAGE);
        }
    }

    pub fn object_at(&self, i: usize, off: u64) -> Option<Object> {
        let pa = table().windows[i]
            .control_pa
            .load(Relaxed)
            .checked_add(off)?;
        self.objects.iter().copied().find(|o| o.pa == pa)
    }
}

/// A register of window `i`'s BAR slot `bar`: its address here, if `width` bytes at `off` are
/// inside the mapped BAR.
pub fn reg_va(i: usize, bar: usize, off: u64, width: u64) -> Option<usize> {
    let w = &table().windows[i];
    if bar >= g::BARS || off.checked_add(width)? > w.bar_len[bar].load(Relaxed) {
        return None;
    }
    Some(window(i) + g::W_BAR + bar * g::BAR_SPAN + off as usize)
}

/// Writes `width` bytes of `value` at `va` (device memory).
pub fn write_reg(va: usize, width: u64, value: u64) {
    // SAFETY: `va` is inside a BAR init mapped into this window (`reg_va`), aligned by the
    // caller's checks; device registers take volatile accesses of their width.
    unsafe {
        match width {
            1 => core::ptr::write_volatile(va as *mut u8, value as u8),
            2 => core::ptr::write_volatile(va as *mut u16, value as u16),
            4 => core::ptr::write_volatile(va as *mut u32, value as u32),
            _ => {
                // Two halves: VirtualBox refuses some 64-bit accesses (ADR-24).
                core::ptr::write_volatile(va as *mut u32, value as u32);
                core::ptr::write_volatile((va + 4) as *mut u32, (value >> 32) as u32);
            }
        }
    }
}

pub fn read_reg(va: usize, width: u64) -> u64 {
    // SAFETY: as `write_reg`.
    unsafe {
        match width {
            1 => core::ptr::read_volatile(va as *const u8) as u64,
            2 => core::ptr::read_volatile(va as *const u16) as u64,
            _ => core::ptr::read_volatile(va as *const u32) as u64,
        }
    }
}

/// A refusal: what, and the value refused.
pub struct Refused(pub Denied, pub u64);

impl From<Denied> for Refused {
    fn from(d: Denied) -> Refused {
        Refused(d, 0)
    }
}

pub struct Guard {
    slots: Vec<Slot>,
    /// ADR-59: the SMMU, where there is one and it started.
    smmu: Option<smmu::Smmu>,
}

impl Guard {
    /// The window of `client`, its state reset if `init` gave the window to a new driver.
    fn window_of(&mut self, client: u64) -> Option<usize> {
        let i = table()
            .windows
            .iter()
            .position(|w| w.client.load(Acquire) == client + 1)?;
        let generation = table().windows[i].generation.load(Acquire);
        if self.slots[i].generation != generation {
            self.slots[i] = Slot {
                generation,
                ..Slot::default()
            };
        }
        Some(i)
    }

    /// `OBJECT`: `len` bytes of the control zone, page aligned and zeroed; above bit 32, the
    /// offset + 1 of the driver's shadow of it in its data zone (0: none).
    pub fn object(&mut self, i: usize, kind: u8, len: u64) -> Result<u64, Refused> {
        let (len, shadow) = (len & 0xffff_ffff, (len >> 32).checked_sub(1));
        let s = &mut self.slots[i];
        let pages = (len as usize).div_ceil(abi::PAGE);
        let zone = table().windows[i].control_len.load(Relaxed) as usize;
        if len == 0 || s.next + pages * abi::PAGE > zone || s.objects.len() >= 64 {
            return Err(Refused(Denied::Field, len));
        }
        let off = s.next;
        s.next += pages * abi::PAGE;
        // SAFETY: inside the control zone, mapped read-write here; the device has no address
        // of these pages yet.
        unsafe {
            core::ptr::write_bytes(
                (window(i) + g::W_CONTROL + off) as *mut u8,
                0,
                pages * abi::PAGE,
            )
        };
        // The zeros in memory, no line left: the device may write these pages (ADR-58).
        libos::dma::from_device(window(i) + g::W_CONTROL + off, pages * abi::PAGE);
        let pa = table().windows[i].control_pa.load(Relaxed) + off as u64;
        s.objects.push(Object { kind, pa, len });
        if let Some(shadow) = shadow {
            s.shadows.push((pa, shadow));
        }
        Ok(off as u64)
    }

    fn handle(&mut self, i: usize, req: &Request) -> Result<u64, Refused> {
        let class = table().windows[i].class.load(Relaxed);
        match req.handle & 0xff {
            g::CONTROL_PA => Ok(table().windows[i].control_pa.load(Relaxed)),
            g::OBJECT => {
                if class == g::XHCI
                    && let Some(off) = xhci::object(self, i, req.offset as u8, req.len)?
                {
                    self.slots[i].clean(i);
                    return Ok(off);
                }
                let off = self.object(i, req.offset as u8, req.len)?;
                if class == g::SDHCI {
                    if req.offset as u8 != dmacheck::sdhci::ADMA_TABLE {
                        return Err(Refused(Denied::Kind, req.offset));
                    }
                    sdhci::object(self, i, off, (req.len >> 32).checked_sub(1))?;
                }
                Ok(off)
            }
            g::REG => {
                let (bar, off, width) = (
                    (req.offset >> 32) as usize,
                    req.offset & 0xffff_ffff,
                    req.handle >> 8 & 0xff,
                );
                if !matches!(width, 1 | 2 | 4 | 8) || off % width.min(4) != 0 {
                    return Err(Refused(Denied::Field, off));
                }
                if class == g::XHCI {
                    return xhci::reg(self, i, bar, off, width, req.len).map(|()| 0);
                }
                let va = reg_va(i, bar, off, width)
                    .ok_or(Refused(Denied::Field, 3 << 48 | (bar as u64) << 32 | off))?;
                match class {
                    g::VIRTIO_PCI | g::VIRTIO_MMIO => {
                        virtio::reg(self, i, bar, off, width, req.len)?
                    }
                    g::NVME => nvme::reg(self, i, bar, off, width, req.len)?,
                    g::E1000 | g::IGB => e1000::reg(self, i, bar, off, width, req.len)?,
                    g::SDHCI => sdhci::reg(self, i, bar, off, width, req.len)?,
                    _ => return Err(Refused(Denied::Kind, off)),
                }
                write_reg(va, width, req.len);
                Ok(0)
            }
            g::CONFIG => config(i, req.offset, req.len).map(|()| 0),
            g::RAMFB_SHOW if class == g::RAMFB => ramfb::show(self, i, req.offset, req.len),
            g::SYNC => {
                let r = match class {
                    g::VIRTIO_PCI | g::VIRTIO_MMIO => virtio::sync(self, i, req.offset, req.len),
                    g::NVME => nvme::sync(self, i, req.offset, req.len),
                    g::XHCI => xhci::sync(self, i, req.offset, req.len),
                    g::E1000 | g::IGB => e1000::sync(self, i, req.offset, req.len),
                    g::SDHCI => sdhci::sync(self, i, req.offset, req.len),
                    _ => Err(Refused(Denied::Kind, 0)),
                };
                // The object synced was written; objects written beside it are touched where.
                if let Some(o) = self.slots[i].object_at(i, req.offset) {
                    self.slots[i].touch(req.offset, o.len);
                }
                self.slots[i].clean(i);
                r
            }
            g::BATCH => self.batch(i, req.offset, req.len),
            _ => Err(Refused(Denied::Kind, req.handle)),
        }
    }

    /// `BATCH`: each entry copied once from the data zone, then handled as a request of its
    /// own (`REG` and `SYNC` only).
    fn batch(&mut self, i: usize, at: u64, count: u64) -> Result<u64, Refused> {
        let bytes = count * g::BATCH_ENTRY as u64;
        let data = self.slots[i].data(i);
        if count as usize > g::BATCH_MAX || !data.holds(data.start.saturating_add(at), bytes) {
            return Err(Refused(Denied::Buffer, at));
        }
        let base = window(i) + g::W_DATA + at as usize;
        for k in 0..count as usize {
            // SAFETY: inside the data zone (checked above), mapped here; read once.
            let word = |w: usize| unsafe {
                core::ptr::read_volatile((base + k * g::BATCH_ENTRY + 8 * w) as *const u64)
            };
            let req = Request {
                op: Op::Control,
                handle: word(0),
                offset: word(1),
                len: word(2),
            };
            if !matches!(req.handle & 0xff, g::REG | g::SYNC) {
                return Err(Refused(Denied::Kind, req.handle));
            }
            self.handle(i, &req)?;
        }
        Ok(count)
    }
}

/// `CONFIG`: the command register's memory-space and interrupt-disable bits only. Bus master
/// stays `init`'s (ADR-24); BARs and MSI capabilities cannot be written.
fn config(i: usize, off: u64, value: u64) -> Result<(), Refused> {
    const MINE: u32 = 1 << 1 | 1 << 10;
    if off != 4 || table().windows[i].config.load(Relaxed) == 0 {
        return Err(Refused(Denied::Field, off));
    }
    let va = window(i) + g::W_CONFIG + 4;
    // SAFETY: init mapped the function's configuration page at W_CONFIG; command and status
    // are the 32-bit word at offset 4. Status bits are write-1-to-clear: written as 0.
    unsafe {
        let old = core::ptr::read_volatile(va as *const u32) & 0xffff;
        core::ptr::write_volatile(va as *mut u32, old & !MINE | value as u32 & MINE);
    }
    Ok(())
}

/// Test builds (`selftest`): `Table::bypass` is honoured.
static TEST: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Test builds (`dmatest smmu`, ADR-59): window `i`'s refused NVMe I/O commands go through, as
/// if this process had a bug; the SMMU must stop the device.
pub fn bypass(i: usize) -> bool {
    TEST.load(Relaxed) && table().bypass.load(Acquire) == i as u64 + 1
}

/// the SMMU's state, for `sysinit` to log (`Reports::smmu`).
fn smmu_state(state: u32) {
    reports().smmu.store(state, Release);
    ipc().seL4_Signal(g::CAP_REPORT as seL4_Word);
}

impl Guard {
    /// What the SMMU blocked since the last request: each ends the driver of that device.
    fn smmu_faults(&mut self) {
        if let Some(s) = self.smmu.as_mut() {
            s.faults(|i, addr| report(i, &Refused(Denied::Iommu, addr)));
        }
    }
}

/// Tells `init` (`Reports`, `NOTIFY_REPORT`), which kills the driver.
fn report(i: usize, r: &Refused) {
    let p = reports();
    let head = p.head.load(Relaxed);
    if head.wrapping_sub(p.tail.load(Acquire)) as usize >= g::REPORTS {
        return; // init is behind: the driver is being killed anyway
    }
    let rec = &p.records[head as usize % g::REPORTS];
    rec.window.store(i as u32, Relaxed);
    rec.what.store(r.0 as u32, Relaxed);
    rec.value.store(r.1, Relaxed);
    p.head.store(head.wrapping_add(1), Release);
    ipc().seL4_Signal(g::CAP_REPORT as seL4_Word);
}

impl Handler for Guard {
    fn request(&mut self, _ctx: &mut Ctx, badge: u64, req: Request) -> Reply {
        if req.op != Op::Control {
            return Reply::Now(Response::err(Status::BadRequest));
        }
        // Only init's cap carries handle 1 (drivers' are minted with 0).
        if ipc::badge_handle(badge) == 1 {
            if req.handle == g::DROP && (req.offset as usize) < g::DRIVERS {
                let i = req.offset as usize;
                if let Some(s) = self.smmu.as_mut() {
                    s.remove(i);
                }
                self.smmu_faults();
                let w = &table().windows[i];
                if self.slots[i].generation == w.generation.load(Acquire) {
                    match w.class.load(Relaxed) {
                        g::NVME => nvme::release(self, i),
                        g::E1000 | g::IGB => e1000::release(i),
                        g::SDHCI => sdhci::release(i),
                        _ => {}
                    }
                }
                self.slots[i] = Slot::default();
                return Reply::Now(Response::ok(0));
            }
            return Reply::Now(Response::err(Status::BadRequest));
        }
        let Some(i) = self.window_of(ipc::badge_client(badge)) else {
            return Reply::Now(Response::err(Status::NotPermitted));
        };
        // The device's SMMU entry first: nothing below can make it reach memory before.
        let generation = self.slots[i].generation;
        let installed = match self.smmu.as_mut() {
            Some(s) => s.install(i, generation),
            None => Ok(()),
        };
        let reply = match installed.and_then(|()| self.handle(i, &req)) {
            Ok(v) => Response::ok(v),
            Err(r) => {
                report(i, &r);
                Response::err(Status::NotPermitted)
            }
        };
        self.smmu_faults();
        Reply::Now(reply)
    }
}

fn main(args: libos::Args) -> i64 {
    libos::dma::configure(&args);
    TEST.store(args.iter().any(|a| a == "selftest"), Relaxed);
    let mut guard = Guard {
        slots: (0..g::DRIVERS).map(|_| Slot::default()).collect(),
        smmu: smmu::Smmu::start(),
    };
    server::run_passive(&mut guard)
}
