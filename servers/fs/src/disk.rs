//! The disk through `blk` (ADR-48): requests in the `BlkPage` both share, data in
//! the disk region (`abi::DMA`, cache slots after `nvme::RESERVED`). The same calls as the NVMe
//! driver had when it lived here: `submit`, `in_flight`, `complete`. A request survives `blk`
//! starting again: the new one sends it to the controller again.

use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};

use abi::blk::{PAGES, REQS};
use libos::sel4::{seL4_IPCBuffer, seL4_Word};
pub use nvme::Error;

fn ipc() -> &'static mut seL4_IPCBuffer {
    // SAFETY: init maps the IPC buffer there; fs is single-threaded.
    unsafe { &mut *(abi::IPC_BUFFER as *mut seL4_IPCBuffer) }
}

pub fn page() -> &'static abi::BlkPage {
    // SAFETY: init maps the BlkPage there before starting fs; it is all atomics.
    unsafe { &*(abi::blk::PAGE_AT as *const abi::BlkPage) }
}

pub struct Disk {
    pub blocks: u64,
    pub block_size: u32,
    model: [u8; 40],
    /// Requests submitted and not yet completed here.
    in_flight: u32,
}

/// Waits for a signal on fs's notification; returns its bits (other than `NOTIFY_BADGE`).
fn wait() -> u64 {
    let (_, bits) = ipc().seL4_Wait(abi::CAP_NOTIFICATION as seL4_Word);
    bits & !abi::NOTIFY_BADGE
}

impl Disk {
    /// Once `blk` is ready. Requests an fs before this one left are waited for first: the disk
    /// would still write their data into the region this one is about to use.
    pub fn new() -> Disk {
        let p = page();
        while p.submitted.load(Acquire) & !p.done.load(Acquire) != 0 {
            wait();
        }
        // `submitted` first: blk must never see a request submitted and not done.
        p.submitted.store(0, Release);
        p.done.store(0, Release);
        while p.generation.load(Acquire) == 0 {
            wait();
        }
        let mut model = [0u8; 40];
        for (k, w) in p.model.iter().enumerate() {
            model[k * 8..k * 8 + 8].copy_from_slice(&w.load(Relaxed).to_le_bytes());
        }
        Disk {
            blocks: p.blocks.load(Relaxed),
            block_size: p.block_size.load(Relaxed),
            model,
            in_flight: 0,
        }
    }

    pub fn model(&self) -> &str {
        core::str::from_utf8(&self.model).unwrap_or("?").trim_end()
    }

    pub fn in_flight(&self) -> u32 {
        self.in_flight
    }

    /// Queues a read or write of `len` bytes (whole blocks, at most `nvme::MAX_IO`) between
    /// block `lba` and the region's pages at byte offsets `pages`. Returns the request's id;
    /// the completion comes through [`Disk::complete`].
    pub fn submit(
        &mut self,
        write: bool,
        lba: u64,
        len: usize,
        pages: &[usize],
    ) -> Result<u16, Error> {
        let bs = self.block_size as usize;
        if len == 0
            || len > nvme::MAX_IO
            || !len.is_multiple_of(bs)
            || pages.len() != len.div_ceil(nvme::PAGE)
            || pages.iter().any(|&p| !p.is_multiple_of(nvme::PAGE))
            || lba + (len / bs) as u64 > self.blocks
        {
            return Err(Error::BadRequest);
        }
        let op = if write {
            abi::blk::WRITE
        } else {
            abi::blk::READ
        };
        self.post(op, lba, len, pages)
    }

    /// queues a Flush: the writes completed before it are durable once it is done
    /// (`blk` completes it at once on a disk without a volatile cache).
    pub fn submit_flush(&mut self) -> Result<u16, Error> {
        self.post(abi::blk::FLUSH, 0, 0, &[])
    }

    fn post(&mut self, op: u32, lba: u64, len: usize, pages: &[usize]) -> Result<u16, Error> {
        let i = (!self.in_flight).trailing_zeros() as usize;
        if i >= REQS {
            return Err(Error::Busy);
        }
        let p = page();
        let r = &p.reqs[i];
        r.op.store(op, Relaxed);
        r.len.store(len as u32, Relaxed);
        r.lba.store(lba, Relaxed);
        for (k, &at) in pages.iter().enumerate().take(PAGES) {
            r.pages[k].store((at / nvme::PAGE) as u32, Relaxed);
        }
        p.submitted.fetch_or(1 << i, Release);
        self.in_flight |= 1 << i;
        ipc().seL4_Signal(abi::blk::CAP_PEER as seL4_Word);
        Ok(i as u16)
    }

    /// Takes the requests `blk` finished: `done(id, result)` for each. Returns how many.
    pub fn complete(&mut self, mut done: impl FnMut(u16, Result<(), Error>)) -> usize {
        let p = page();
        let finished = p.done.load(Acquire) & self.in_flight;
        if finished == 0 {
            return 0;
        }
        let mut bits = finished;
        while bits != 0 {
            let i = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            let status = p.reqs[i].status.load(Relaxed);
            done(
                i as u16,
                match status {
                    0 => Ok(()),
                    u32::MAX => Err(Error::BadRequest),
                    s => Err(Error::Command(s as u16)),
                },
            );
        }
        // `submitted` first, as in `new`.
        p.submitted.fetch_and(!finished, Release);
        p.done.fetch_and(!finished, Release);
        self.in_flight &= !finished;
        finished.count_ones() as usize
    }
}

/// Waits until the disk has no request in flight. Returns the first error and the other
/// signals that arrived meanwhile (timer, clients ended), which the caller must not lose.
pub fn wait_disk(disk: &mut Disk) -> (Result<(), Error>, u64) {
    let (mut first, mut other) = (Ok(()), 0);
    loop {
        disk.complete(|_, r| first = first.and(r));
        if disk.in_flight() == 0 {
            return (first, other);
        }
        other |= wait() & !abi::blk::NOTIFY_DONE;
    }
}
