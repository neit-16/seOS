//! `blk` (ADR-48): the disk's driver, a process of its own: NVMe, or an
//! SD card behind an SD host controller when the machine has no NVMe controller. `fs` puts requests in the
//! `BlkPage` both share and rings; `blk` gives them to the controller, which reads and writes
//! `fs`'s cache directly (the disk region, `init`'s, mapped in both at `abi::DMA`). If `blk`
//! crashes, `init` starts it again; the new one sends every request not yet done again, so
//! `fs` and its callers see nothing but a delay.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::String;
use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};

use abi::blk::{PAGE_AT, PAGES, REQS};
use libos::sel4::{seL4_IPCBuffer, seL4_Word};
use libos::{eprintln, println};
use server::{Ctx, Handler, Reply, Request, Response, Status};

libos::entry!(main);

const _: () = assert!(REQS == nvme::QUEUE - 1 && PAGES == nvme::MAX_IO / nvme::PAGE);
// `fs` lays out its cache after `nvme::RESERVED` whatever the disk; ids index `of` alike.
const _: () = assert!(sdhci::RESERVED == nvme::RESERVED && sdhci::QUEUE == nvme::QUEUE);
const _: () = assert!(sdhci::MAX_IO == nvme::MAX_IO);

fn ipc() -> &'static mut seL4_IPCBuffer {
    // SAFETY: init maps the IPC buffer there; blk is single-threaded.
    unsafe { &mut *(abi::IPC_BUFFER as *mut seL4_IPCBuffer) }
}

/// ADR-51: the controller through `dmaguard`. A refusal means this driver asked
/// for what it must not (`init` is ending it): stop here.
fn guard(code: u64, offset: u64, len: u64) -> u64 {
    libos::Handle::from_slot(abi::dmaguard::CAP_GUARD)
        .call(ipc::Op::Control, code, offset, len)
        .expect("dmaguard refused a request")
}

struct Guarded;

static GUARD: Guarded = Guarded;

impl nvme::Guard for Guarded {
    fn write(&self, reg: usize, value: u32) {
        guard(abi::dmaguard::REG | 4 << 8, reg as u64, value as u64);
    }

    fn object(&self, kind: u8, bytes: usize, shadow: Option<usize>) -> usize {
        let shadow = shadow.map_or(0, |s| s as u64 + 1);
        guard(
            abi::dmaguard::OBJECT,
            kind as u64,
            bytes as u64 | shadow << 32,
        ) as usize
    }

    fn sync(&self, sq: usize, tail: u16) {
        guard(abi::dmaguard::SYNC, sq as u64, tail as u64);
    }

    fn control(&self) -> (usize, u64) {
        (
            abi::dmaguard::CONTROL,
            guard(abi::dmaguard::CONTROL_PA, 0, 0),
        )
    }

    fn clean(&self, va: usize, len: usize) {
        libos::dma::to_device(va, len);
    }

    fn clean_invalidate(&self, va: usize, len: usize) {
        libos::dma::from_device(va, len);
    }
}

impl sdhci::Guard for Guarded {
    fn write(&self, reg: usize, width: u8, value: u32) {
        guard(
            abi::dmaguard::REG | (width as u64) << 8,
            reg as u64,
            value as u64,
        );
    }

    fn object(&self, kind: u8, bytes: usize, shadow: Option<usize>) -> usize {
        nvme::Guard::object(self, kind, bytes, shadow)
    }

    fn sync(&self, table: usize, entries: u16) {
        guard(abi::dmaguard::SYNC, table as u64, entries as u64);
    }

    fn control(&self) -> (usize, u64) {
        nvme::Guard::control(self)
    }
}

/// The controller `blk` drives. A failed request's status for `fs` is the NVMe status, the SD
/// error interrupt bits above 0xffff, or `u32::MAX`.
// One value for the process's life: the variants' sizes do not matter.
#[allow(clippy::large_enum_variant)]
enum Disk {
    Nvme(nvme::Nvme),
    Sd(sdhci::Sd),
}

impl Disk {
    fn submit(&mut self, write: bool, lba: u64, len: usize, pages: &[usize]) -> Result<u16, u32> {
        match self {
            Disk::Nvme(d) => d.submit(write, lba, len, pages).map_err(nvme_status),
            Disk::Sd(d) => d.submit(write, lba, len, pages).map_err(sd_status),
        }
    }

    fn submit_flush(&mut self) -> Result<u16, u32> {
        match self {
            Disk::Nvme(d) => d.submit_flush().map_err(nvme_status),
            // No volatile cache (`vwc` false): never asked.
            Disk::Sd(_) => Err(u32::MAX),
        }
    }

    fn flush(&mut self) {
        match self {
            Disk::Nvme(d) => d.flush(),
            Disk::Sd(d) => d.flush(),
        }
    }

    fn in_flight(&self) -> u32 {
        match self {
            Disk::Nvme(d) => d.in_flight(),
            Disk::Sd(d) => d.in_flight(),
        }
    }

    fn complete(&mut self, mut done: impl FnMut(u16, Result<(), u32>)) -> usize {
        match self {
            Disk::Nvme(d) => d.complete(|id, r| done(id, r.map_err(nvme_status))),
            Disk::Sd(d) => d.complete(|id, r| done(id, r.map_err(sd_status))),
        }
    }

    fn attack(&mut self, pa: u64) {
        match self {
            Disk::Nvme(d) => d.attack(pa),
            Disk::Sd(d) => d.attack(pa),
        }
    }

    fn model(&self) -> &str {
        match self {
            Disk::Nvme(d) => d.model(),
            Disk::Sd(d) => d.model(),
        }
    }

    /// Block size, blocks, volatile write cache.
    fn geometry(&self) -> (u32, u64, bool) {
        match self {
            Disk::Nvme(d) => (d.block_size, d.blocks, d.vwc),
            Disk::Sd(d) => (d.block_size, d.blocks, d.vwc),
        }
    }
}

fn nvme_status(e: nvme::Error) -> u32 {
    match e {
        nvme::Error::Command(s) => s as u32,
        _ => u32::MAX,
    }
}

fn sd_status(e: sdhci::Error) -> u32 {
    match e {
        sdhci::Error::Command(_, bits) => 0x1_0000 | bits as u32,
        _ => u32::MAX,
    }
}

fn page() -> &'static abi::BlkPage {
    // SAFETY: init maps the BlkPage there before starting blk; it is all atomics.
    unsafe { &*(PAGE_AT as *const abi::BlkPage) }
}

fn signal_fs() {
    ipc().seL4_Signal(abi::blk::CAP_PEER as seL4_Word);
}

struct Blk {
    disk: Disk,
    /// Requests given to the controller, and the request of each command id.
    taken: u32,
    of: [u8; nvme::QUEUE],
    dma_len: usize,
    /// Test builds: crash once the next commands are in flight (`fs::BLK_CRASH`).
    crash: bool,
}

impl Blk {
    /// Gives the controller every request submitted and not yet taken.
    fn take(&mut self) {
        let p = page();
        // `done` first: fs clears `submitted` before `done`, so a cleared `done` read here
        // orders a cleared `submitted` after it. The other order could see a finished request's
        // old `submitted` with its new `done` and send it to the disk again (a time slice may end
        // between the two loads: blk and fs share a priority).
        let done = p.done.load(Acquire);
        let mut new = p.submitted.load(Acquire) & !done & !self.taken;
        while new != 0 {
            let i = new.trailing_zeros() as usize;
            new &= new - 1;
            let r = &p.reqs[i];
            let len = r.len.load(Relaxed) as usize;
            let mut pages = [0usize; PAGES];
            let n = len.div_ceil(nvme::PAGE).min(PAGES);
            for (k, at) in pages[..n].iter_mut().enumerate() {
                *at = r.pages[k].load(Relaxed) as usize * nvme::PAGE;
            }
            let op = r.op.load(Relaxed);
            // fs's pages are not trusted past the region: the controller would DMA anywhere.
            let result = if op == abi::blk::FLUSH {
                if !self.disk.geometry().2 {
                    // No volatile cache: what completed is already durable.
                    self.finish(i, Ok(()));
                    continue;
                }
                self.disk.submit_flush()
            } else if pages[..n].iter().any(|&at| at + nvme::PAGE > self.dma_len) {
                Err(u32::MAX)
            } else {
                let write = op == abi::blk::WRITE;
                // fs's data in memory for a write; for a read, no line of the pages left to be
                // written back over what the disk puts there (ADR-58).
                for &at in &pages[..n] {
                    if write {
                        libos::dma::to_device(abi::DMA + at, nvme::PAGE);
                    } else {
                        libos::dma::from_device(abi::DMA + at, nvme::PAGE);
                    }
                }
                self.disk
                    .submit(write, r.lba.load(Relaxed), len, &pages[..n])
            };
            self.taken |= 1 << i;
            match result {
                Ok(id) => self.of[id as usize] = i as u8,
                Err(e) => self.finish(i, Err(e)),
            }
        }
        // the batch, shown to the controller in one request to dmaguard.
        self.disk.flush();
        if self.crash && self.disk.in_flight() != 0 {
            panic!("crash requested with commands in flight (test build)");
        }
    }

    fn finish(&mut self, i: usize, result: Result<(), u32>) {
        let p = page();
        // What the disk read, not lines fetched before it wrote (ADR-58).
        let r = &p.reqs[i];
        if result.is_ok() && r.op.load(Relaxed) == abi::blk::READ {
            let n = (r.len.load(Relaxed) as usize)
                .div_ceil(nvme::PAGE)
                .min(PAGES);
            for k in 0..n {
                let at = r.pages[k].load(Relaxed) as usize * nvme::PAGE;
                if at + nvme::PAGE <= self.dma_len {
                    libos::dma::from_device(abi::DMA + at, nvme::PAGE);
                }
            }
        }
        p.reqs[i].status.store(result.err().unwrap_or(0), Relaxed);
        p.done.fetch_or(1 << i, Release);
        self.taken &= !(1 << i);
    }
}

impl Handler for Blk {
    /// blk has no clients.
    fn request(&mut self, _ctx: &mut Ctx, _badge: u64, _req: Request) -> Reply {
        Reply::Now(Response::err(Status::BadRequest))
    }

    fn notified(&mut self, _ctx: &mut Ctx, bits: u64) {
        // Test builds: the "bad driver"; dmaguard refuses, init ends blk.
        if bits & abi::NOTIFY_ATTACK != 0 {
            self.disk.attack(page().attack.load(Acquire));
        }
        let mut finished = false;
        if bits & abi::NOTIFY_IRQ != 0 {
            let mut done = [(0u16, Ok(())); nvme::QUEUE];
            let mut n = 0;
            self.disk.complete(|id, r| {
                done[n] = (id, r);
                n += 1;
            });
            // The controller's queue is read: the line may be acknowledged (it may be shared).
            ipc().seL4_IRQHandler_Ack(abi::CAP_IRQ as seL4_Word);
            for &(id, r) in &done[..n] {
                let i = self.of[id as usize] as usize;
                self.finish(i, r);
            }
            finished = n != 0;
        }
        if page().crash.swap(0, Relaxed) != 0 {
            self.crash = true;
        }
        self.take();
        if finished || page().done.load(Relaxed) & !self.taken != 0 {
            signal_fs();
        }
    }
}

/// Sets up the disk's controller: its registers, interrupt line and queues, in the disk
/// region. An NVMe controller if there is one, else an SD host controller (`sysinit` chose the
/// same for `dmaguard`'s class).
fn start() -> Result<Blk, String> {
    let mut list = [abi::PciInfo::default(); 32];
    let n = libos::sys::pci_devices(&mut list).unwrap_or(0);
    let find = |class: u32| list[..n].iter().find(|d| d.class >> 8 == class);
    let (dev, sd) = match (find(0x0108), find(0x0805)) {
        (Some(d), _) => (d, false),
        (None, Some(d)) => (d, true),
        _ => {
            return Err(String::from(
                "no NVMe or SD host controller on the PCIe bus",
            ));
        }
    };
    let regs = libos::sys::map_pci(dev.bdf, 0).map_err(|e| alloc::format!("BAR 0: {e:?}"))?;
    let (dma_pa, dma_len) = (
        page().dma_pa.load(Acquire),
        page().dma_len.load(Acquire) as usize,
    );
    if dma_pa == 0 || dma_len <= nvme::RESERVED {
        return Err(String::from("no disk region"));
    }
    // A previous blk's queues (a restart) were deleted by dmaguard when it ended (ADR-51:
    // before the reset `new` does, which in QEMU would leave their completions uncounted).
    libos::sys::pci_irq(dev.irq).map_err(|e| alloc::format!("IRQ: {e:?}"))?;
    // SAFETY: init mapped BAR 0 at `regs` (read-only), the disk region at abi::DMA and the
    // control zone at CONTROL for this process.
    let disk = if sd {
        Disk::Sd(
            unsafe { sdhci::Sd::new(regs, abi::DMA, dma_pa, &GUARD) }
                .map_err(|e| alloc::format!("SD: {e:?}"))?,
        )
    } else {
        Disk::Nvme(
            unsafe { nvme::Nvme::new(regs, abi::DMA, dma_pa, &GUARD) }
                .map_err(|e| alloc::format!("{e:?}"))?,
        )
    };
    Ok(Blk {
        disk,
        taken: 0,
        of: [0; nvme::QUEUE],
        dma_len,
        crash: false,
    })
}

fn main(args: libos::Args) -> i64 {
    libos::dma::configure(&args);
    let mut blk = match start() {
        Ok(b) => b,
        Err(e) => {
            eprintln!("blk: {e}");
            // 1 (not a crash): init leaves the restart to svcmgr's backoff.
            return 1;
        }
    };
    let p = page();
    let mut model = [0u8; 40];
    for (m, b) in model
        .iter_mut()
        .zip(blk.disk.model().bytes().chain(core::iter::repeat(b' ')))
    {
        *m = b;
    }
    for (k, w) in p.model.iter().enumerate() {
        w.store(
            u64::from_le_bytes(model[k * 8..k * 8 + 8].try_into().unwrap()),
            Relaxed,
        );
    }
    let (block_size, blocks, vwc) = blk.disk.geometry();
    p.block_size.store(block_size, Relaxed);
    p.blocks.store(blocks, Relaxed);
    let generation = p.generation.fetch_add(1, Release) + 1;
    if generation == 1 {
        println!(
            "blk: {}{} ({} MiB, {} B blocks{})",
            if matches!(blk.disk, Disk::Nvme(_)) {
                "NVMe "
            } else {
                ""
            },
            blk.disk.model(),
            (blocks * block_size as u64) >> 20,
            block_size,
            if vwc { ", volatile cache" } else { "" }
        );
    } else {
        println!("blk: started again; sending the requests in progress again");
    }
    // Requests left by the one before (a restart), and fs waiting for the controller.
    blk.take();
    signal_fs();
    server::run(&mut blk)
}
