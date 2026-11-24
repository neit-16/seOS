//! The block cache: fixed-size, in the DMA region, so the disk reads straight into it.
//! Least recently used blocks are replaced. Sequential misses read ahead 128 KiB, doubled on
//! each next one up to 512 KiB (a quarter of the cache at most), in commands the disk runs
//! together; modified blocks stay in the cache until `flush` (on `sync`, when a dirty block must be
//! replaced, or a second after the first write through `devices::ALARM`).

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use libos::sel4::{seL4_IPCBuffer, seL4_Word};

pub const BLOCK: usize = ext2::BLOCK;
/// Blocks read ahead on a sequential miss: 128 KiB, then doubled up to 512 KiB. a
/// cold read of `/bin/wasm` (1.3 MB) waited for the disk 11 times at 128 KiB.
const READ_AHEAD: u64 = 32;
const READ_AHEAD_MAX: u64 = 128;
/// Pages per disk command.
const PER_IO: usize = nvme::MAX_IO / nvme::PAGE;

pub struct Cache {
    pub disk: nvme::Nvme,
    /// First disk block of the partition and disk blocks per cache block.
    start: u64,
    per_block: u64,
    /// Cache blocks in the partition.
    pub len: u64,
    tag: Vec<u64>,
    stamp: Vec<u64>,
    dirty: Vec<bool>,
    map: BTreeMap<u64, usize>,
    clock: u64,
    last_miss: u64,
    /// Blocks the last sequential miss read ahead (0 after a random one).
    ahead: u64,
    pub dirty_count: usize,
    /// A `NOTIFY_TIMER` signal arrived while waiting for the disk.
    pub timer_pending: bool,
    /// Signals that arrived while waiting for the disk, other than the disk's own.
    pub other_signals: u64,
    pub hits: u64,
    pub misses: u64,
}

fn ipc() -> &'static mut seL4_IPCBuffer {
    // SAFETY: init maps the IPC buffer there; fs is single-threaded.
    unsafe { &mut *(abi::IPC_BUFFER as *mut seL4_IPCBuffer) }
}

/// Acknowledges the disk's interrupt line (on a shared line, tells `init` this driver is done).
pub fn ack_irq() {
    ipc().seL4_IRQHandler_Ack(abi::CAP_IRQ as seL4_Word);
}

/// Waits until the disk has no command in flight. Returns the first command error and the other
/// signals that arrived meanwhile (timer, clients ended), which the caller must not lose.
pub fn wait_disk(disk: &mut nvme::Nvme) -> (Result<(), nvme::Error>, u64) {
    let (mut first, mut other) = (Ok(()), 0);
    while disk.in_flight() != 0 {
        let (_, bits) = ipc().seL4_Wait(abi::CAP_NOTIFICATION as seL4_Word);
        let bits = bits & !abi::NOTIFY_BADGE;
        if bits & abi::NOTIFY_IRQ != 0 {
            disk.complete(|_, r| first = first.and(r));
            ack_irq();
        }
        other |= bits & !abi::NOTIFY_IRQ;
    }
    (first, other)
}

/// DMA offset of cache slot `i`.
fn slot_at(i: usize) -> usize {
    nvme::RESERVED + i * BLOCK
}

pub fn dma(off: usize, len: usize) -> &'static mut [u8] {
    // SAFETY: init mapped dma_len() bytes at abi::DMA; fs is single-threaded, and callers keep
    // `off + len` inside the region.
    unsafe { core::slice::from_raw_parts_mut((abi::DMA + off) as *mut u8, len) }
}

/// Bytes of the DMA region: `abi::DMA_SIZE`, or less from `dma_kib=` (headless builds).
pub static DMA_LEN: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(abi::DMA_SIZE);

pub fn dma_len() -> usize {
    DMA_LEN.load(core::sync::atomic::Ordering::Relaxed)
}

/// Cache slots that fit in the DMA region after the driver's queues.
pub fn max_slots() -> usize {
    (dma_len() - nvme::RESERVED) / BLOCK
}

impl Cache {
    /// A cache of `slots` blocks over the partition at disk byte `start` of `len` bytes.
    pub fn new(disk: nvme::Nvme, start: u64, len: u64, slots: usize) -> Cache {
        let bs = disk.block_size as u64;
        let slots = slots.clamp(PER_IO * 2, max_slots());
        Cache {
            start: start / bs,
            per_block: BLOCK as u64 / bs,
            len: len / BLOCK as u64,
            disk,
            tag: alloc::vec![u64::MAX; slots],
            stamp: alloc::vec![0; slots],
            dirty: alloc::vec![false; slots],
            map: BTreeMap::new(),
            clock: 0,
            last_miss: u64::MAX - 1,
            ahead: 0,
            dirty_count: 0,
            timer_pending: false,
            other_signals: 0,
            hits: 0,
            misses: 0,
        }
    }

    pub fn slots(&self) -> usize {
        self.tag.len()
    }

    /// Waits for every disk command in flight; the first error, if any.
    pub fn wait_all(&mut self) -> Result<(), nvme::Error> {
        let (result, bits) = wait_disk(&mut self.disk);
        self.timer_pending |= bits & abi::NOTIFY_TIMER != 0;
        self.other_signals |= bits & !abi::NOTIFY_TIMER;
        result
    }

    /// Changes the number of cache slots (after writing everything back).
    pub fn set_slots(&mut self, slots: usize) {
        if self.flush().is_err() {
            return;
        }
        let slots = slots.clamp(PER_IO * 2, max_slots());
        self.tag = alloc::vec![u64::MAX; slots];
        self.stamp = alloc::vec![0; slots];
        self.dirty = alloc::vec![false; slots];
        self.map.clear();
    }

    /// Queues one command, first waiting for room in the queue.
    fn submit(&mut self, write: bool, block: u64, pages: &[usize]) -> Result<(), nvme::Error> {
        if self.disk.in_flight().count_ones() as usize >= nvme::QUEUE - 1 {
            self.wait_all()?;
        }
        let lba = self.start + block * self.per_block;
        self.disk
            .submit(write, lba, pages.len() * BLOCK, pages)
            .map(drop)
    }

    /// The `count` least recently used slots, empty ones first. in one pass; a pass
    /// for each block read ahead was most of a cold read of `/bin/wasm` (1.3 MB, 500 slots).
    fn victims(&self, count: usize) -> Vec<usize> {
        let mut all: Vec<usize> = (0..self.slots()).collect();
        let key = |i: &usize| (self.tag[*i] != u64::MAX, self.stamp[*i]);
        if count < all.len() {
            all.select_nth_unstable_by_key(count, key);
        }
        all.truncate(count);
        all
    }

    /// Writes back every dirty block, adjacent blocks in one command.
    pub fn flush(&mut self) -> Result<(), nvme::Error> {
        let mut dirty: Vec<(u64, usize)> = (0..self.slots())
            .filter(|&i| self.dirty[i])
            .map(|i| (self.tag[i], i))
            .collect();
        dirty.sort_unstable();
        let mut i = 0;
        while i < dirty.len() {
            let mut pages = Vec::new();
            let first = dirty[i].0;
            while i < dirty.len()
                && dirty[i].0 == first + pages.len() as u64
                && pages.len() < PER_IO
            {
                pages.push(slot_at(dirty[i].1));
                i += 1;
            }
            self.submit(true, first, &pages)?;
        }
        self.wait_all()?;
        for (_, s) in dirty {
            self.dirty[s] = false;
        }
        self.dirty_count = 0;
        Ok(())
    }

    fn get_block(&mut self, n: u64) -> Result<usize, nvme::Error> {
        self.clock += 1;
        if let Some(&s) = self.map.get(&n) {
            self.stamp[s] = self.clock;
            self.hits += 1;
            return Ok(s);
        }
        self.misses += 1;
        // Read ahead when the previous miss was the block before; stop at a cached block.
        let mut count = 1;
        if n == self.last_miss.wrapping_add(1) {
            let most = READ_AHEAD_MAX.min(self.slots() as u64 / 4).max(READ_AHEAD);
            self.ahead = (self.ahead * 2).clamp(READ_AHEAD, most);
            while count < self.ahead && n + count < self.len && !self.map.contains_key(&(n + count))
            {
                count += 1;
            }
        } else {
            self.ahead = 0;
        }
        self.last_miss = n + count - 1;
        let slots = self.victims(count as usize);
        if slots.iter().any(|&s| self.dirty[s]) {
            // Replacing a modified block: write everything back first (it batches well).
            self.flush()?;
        }
        for (k, &s) in slots.iter().enumerate() {
            if self.tag[s] != u64::MAX {
                self.map.remove(&self.tag[s]);
            }
            self.tag[s] = n + k as u64;
            self.stamp[s] = self.clock;
            self.map.insert(n + k as u64, s);
        }
        let result = (|| {
            for (k, chunk) in slots.chunks(PER_IO).enumerate() {
                let pages: Vec<usize> = chunk.iter().map(|&s| slot_at(s)).collect();
                self.submit(false, n + (k * PER_IO) as u64, &pages)?;
            }
            self.wait_all()
        })();
        if let Err(e) = result {
            for &s in &slots {
                self.map.remove(&self.tag[s]);
                self.tag[s] = u64::MAX;
            }
            return Err(e);
        }
        Ok(slots[0])
    }
}

impl ext2::Blocks for Cache {
    fn get(&mut self, n: u64) -> Result<&mut [u8], ext2::Error> {
        if n >= self.len {
            return Err(ext2::Error::Corrupt);
        }
        let s = self.get_block(n).map_err(|_| ext2::Error::Io)?;
        Ok(dma(slot_at(s), BLOCK))
    }

    fn dirty(&mut self, n: u64) {
        if let Some(&s) = self.map.get(&n)
            && !self.dirty[s]
        {
            self.dirty[s] = true;
            self.dirty_count += 1;
        }
    }
}
