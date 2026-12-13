//! The block cache: fixed-size, in the disk region (shared with `blk`, ADR-48), so the
//! disk reads straight into it.
//! Least recently used blocks are replaced. Sequential misses read ahead 128 KiB, doubled on
//! each next one up to 512 KiB (a quarter of the cache at most), in commands the disk runs
//! together; modified blocks stay in the cache until `flush` (on `sync`, when a dirty block must be
//! replaced, or a second after the first write through `devices::ALARM`).
//!
//! ADR-52: with an ext3 journal, a flush writes file data first, then the metadata
//! as one journal transaction (committed), then the metadata home, then marks the journal
//! empty; each step waits for the one before. A crash leaves the metadata either as it was or
//! as the committed transaction says (replayed at the next mount).

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use crate::disk::{Disk, wait_disk};
use libos::eprintln;

pub const BLOCK: usize = ext2::BLOCK;
/// Blocks read ahead on a sequential miss: 128 KiB, then doubled up to 512 KiB. a
/// cold read of `/bin/wasm` (1.3 MB) waited for the disk 11 times at 128 KiB.
const READ_AHEAD: u64 = 32;
const READ_AHEAD_MAX: u64 = 128;
/// Pages per disk command.
const PER_IO: usize = nvme::MAX_IO / nvme::PAGE;

pub struct Cache {
    pub disk: Disk,
    /// First disk block of the partition and disk blocks per cache block.
    start: u64,
    per_block: u64,
    /// Cache blocks in the partition.
    pub len: u64,
    tag: Vec<u64>,
    stamp: Vec<u64>,
    /// Each slot: clean, or modified metadata, or modified file data (the last marking wins).
    dirty: Vec<Dirty>,
    /// the file system's journal, if it has one.
    journal: Option<ext2::journal::Journal>,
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Dirty {
    Clean,
    Meta,
    Data,
}

/// DMA offset of cache slot `i`.
fn slot_at(i: usize) -> usize {
    nvme::RESERVED + i * BLOCK
}

/// Pages at the end of the region for blocks a flush makes (journal descriptors, commit, the
/// journal's superblock): never cache slots.
const STAGING: usize = 4;

/// DMA offset of staging page `k`.
fn staging(k: usize) -> usize {
    nvme::RESERVED + (max_slots() + k) * BLOCK
}

pub fn dma(off: usize, len: usize) -> &'static mut [u8] {
    // SAFETY: init mapped dma_len() bytes at abi::DMA; fs is single-threaded, and callers keep
    // `off + len` inside the region.
    unsafe { core::slice::from_raw_parts_mut((abi::DMA + off) as *mut u8, len) }
}

/// Bytes of the disk region: `BlkPage::dma_len`, which `init` sets (less on headless builds).
pub static DMA_LEN: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(abi::DMA_SIZE);

pub fn dma_len() -> usize {
    DMA_LEN.load(core::sync::atomic::Ordering::Relaxed)
}

/// Cache slots that fit in the DMA region after the driver's queues and the staging pages.
pub fn max_slots() -> usize {
    (dma_len() - nvme::RESERVED) / BLOCK - STAGING
}

impl Cache {
    /// A cache of `slots` blocks over the partition at disk byte `start` of `len` bytes.
    pub fn new(disk: Disk, start: u64, len: u64, slots: usize) -> Cache {
        let bs = disk.block_size as u64;
        let slots = slots.clamp(PER_IO * 2, max_slots());
        Cache {
            start: start / bs,
            per_block: BLOCK as u64 / bs,
            len: len / BLOCK as u64,
            disk,
            tag: alloc::vec![u64::MAX; slots],
            stamp: alloc::vec![0; slots],
            dirty: alloc::vec![Dirty::Clean; slots],
            journal: None,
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

    /// modified metadata blocks (a transaction's size so far).
    pub fn meta_dirty(&self) -> usize {
        self.dirty.iter().filter(|&&d| d == Dirty::Meta).count()
    }

    /// whether metadata goes through a journal.
    pub fn journaled(&self) -> bool {
        self.journal.is_some()
    }

    /// Waits for every disk command in flight; the first error, if any.
    pub fn wait_all(&mut self) -> Result<(), nvme::Error> {
        let (result, bits) = wait_disk(&mut self.disk);
        self.timer_pending |= bits & abi::NOTIFY_TIMER != 0;
        self.other_signals |= bits & !abi::NOTIFY_TIMER;
        result
    }

    /// makes the writes completed so far durable (an NVMe Flush when the disk has a
    /// volatile cache), so the journal's steps reach the medium in order.
    fn barrier(&mut self) -> Result<(), nvme::Error> {
        if self.disk.in_flight().count_ones() as usize >= nvme::QUEUE - 1 {
            self.wait_all()?;
        }
        self.disk.submit_flush()?;
        self.wait_all()
    }

    /// Changes the number of cache slots (after writing everything back).
    pub fn set_slots(&mut self, slots: usize) {
        if self.flush().is_err() {
            return;
        }
        let slots = slots.clamp(PER_IO * 2, max_slots());
        self.tag = alloc::vec![u64::MAX; slots];
        self.stamp = alloc::vec![0; slots];
        self.dirty = alloc::vec![Dirty::Clean; slots];
        self.map.clear();
    }

    /// ADR-64: reads or writes `buf` (whole cache blocks, at most the cache's
    /// slots) at disk byte `at`, outside the cached file systems (a slot not running, the
    /// slots' state). The caller syncs the file system first (its counts); what is still dirty
    /// is written back here. The cache's slots carry the data, so it starts empty again. A write with `barrier` is on the medium, after everything before it.
    pub fn raw(
        &mut self,
        write: bool,
        at: u64,
        buf: &mut [u8],
        barrier: bool,
    ) -> Result<(), nvme::Error> {
        let n = buf.len() / BLOCK;
        if !buf.len().is_multiple_of(BLOCK) || n > self.slots() {
            return Err(nvme::Error::BadRequest);
        }
        self.flush()?;
        if write && barrier {
            self.barrier()?;
        }
        self.map.clear();
        self.tag.fill(u64::MAX);
        if write {
            for (i, b) in buf.chunks(BLOCK).enumerate() {
                dma(slot_at(i), BLOCK).copy_from_slice(b);
            }
        }
        let bs = self.disk.block_size as u64;
        let all: Vec<usize> = (0..n).map(slot_at).collect();
        for (k, pages) in all.chunks(PER_IO).enumerate() {
            if self.disk.in_flight().count_ones() as usize >= nvme::QUEUE - 1 {
                self.wait_all()?;
            }
            let lba = (at + (k * PER_IO * BLOCK) as u64) / bs;
            self.disk.submit(write, lba, pages.len() * BLOCK, pages)?;
        }
        self.wait_all()?;
        if write && barrier {
            self.barrier()?;
        }
        if !write {
            for (i, b) in buf.chunks_mut(BLOCK).enumerate() {
                b.copy_from_slice(dma(slot_at(i), BLOCK));
            }
        }
        Ok(())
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
    /// modified metadata last (writing it means a transaction, which only commits
    /// whole between requests: `flush`).
    fn victims(&self, count: usize) -> Vec<usize> {
        let mut all: Vec<usize> = (0..self.slots()).collect();
        let key = |i: &usize| {
            (
                self.dirty[*i] == Dirty::Meta,
                self.tag[*i] != u64::MAX,
                self.stamp[*i],
            )
        };
        if count < all.len() {
            all.select_nth_unstable_by_key(count, key);
        }
        all.truncate(count);
        all
    }

    /// Writes `blocks` (disk block, DMA page), adjacent disk blocks in one command, and waits.
    fn write_all(&mut self, mut blocks: Vec<(u64, usize)>) -> Result<(), nvme::Error> {
        blocks.sort_unstable();
        let mut i = 0;
        while i < blocks.len() {
            let mut pages = Vec::new();
            let first = blocks[i].0;
            while i < blocks.len()
                && blocks[i].0 == first + pages.len() as u64
                && pages.len() < PER_IO
            {
                pages.push(blocks[i].1);
                i += 1;
            }
            self.submit(true, first, &pages)?;
        }
        self.wait_all()
    }

    /// Writes back every dirty block; with a journal, file data, then the metadata through
    /// the journal (module doc).
    pub fn flush(&mut self) -> Result<(), nvme::Error> {
        let of = |kind: Dirty, c: &Cache| -> Vec<(u64, usize)> {
            (0..c.slots())
                .filter(|&i| c.dirty[i] == kind)
                .map(|i| (c.tag[i], i))
                .collect()
        };
        let (data, meta) = (of(Dirty::Data, self), of(Dirty::Meta, self));
        let journaled = self.journal.as_ref().is_some_and(|j| j.fits(meta.len()));
        if !journaled {
            let all = data
                .iter()
                .chain(&meta)
                .map(|&(b, s)| (b, slot_at(s)))
                .collect();
            self.write_all(all)?;
        } else {
            self.write_all(data.iter().map(|&(b, s)| (b, slot_at(s))).collect())?;
            self.journal_meta(&meta)?;
        }
        // What `sync` and `fsync` promise: on the medium, not in the disk's cache.
        if !data.is_empty() || !meta.is_empty() {
            self.barrier()?;
        }
        for &(_, s) in data.iter().chain(&meta) {
            self.dirty[s] = Dirty::Clean;
        }
        self.dirty_count = 0;
        Ok(())
    }

    /// Writes the modified file data only (no transaction).
    fn flush_data(&mut self) -> Result<(), nvme::Error> {
        let data: Vec<(u64, usize)> = (0..self.slots())
            .filter(|&i| self.dirty[i] == Dirty::Data)
            .map(|i| (self.tag[i], i))
            .collect();
        self.write_all(data.iter().map(|&(b, s)| (b, slot_at(s))).collect())?;
        for &(_, s) in &data {
            self.dirty[s] = Dirty::Clean;
        }
        self.dirty_count -= data.len();
        Ok(())
    }

    /// The metadata as one transaction (ADR-52): descriptors, copies and the journal pointing
    /// at it; the commit; the blocks home; the journal empty. Each step waits for the last.
    fn journal_meta(&mut self, meta: &[(u64, usize)]) -> Result<(), nvme::Error> {
        let journal = self.journal.as_mut().unwrap();
        if meta.is_empty() {
            // A transaction replayed at mount stays until its blocks are home: they were
            // written as data just now.
            if journal.start != 0 {
                let empty = journal.emptied(journal.sequence);
                dma(staging(0), BLOCK).copy_from_slice(&empty.1);
                self.barrier()?;
                self.write_all(alloc::vec![(empty.0, staging(0))])?;
            }
            return Ok(());
        }
        let homes: Vec<u64> = meta.iter().map(|m| m.0).collect();
        let words: Vec<u32> = meta
            .iter()
            .map(|m| {
                let b = dma(slot_at(m.1), 4);
                u32::from_be_bytes([b[0], b[1], b[2], b[3]])
            })
            .collect();
        let plan = journal.plan(&homes, &mut |i| words[i]);
        journal.start = 0;
        if plan.descriptors.len() + 1 > STAGING - 1 {
            return Err(nvme::Error::BadRequest); // `fits` keeps a cache's worth to two
        }
        let mut writes = Vec::new();
        for (k, (at, d)) in plan.descriptors.iter().enumerate() {
            dma(staging(k), BLOCK).copy_from_slice(d);
            writes.push((*at, staging(k)));
        }
        let live = STAGING - 1;
        dma(staging(live), BLOCK).copy_from_slice(&plan.live.1);
        writes.push((plan.live.0, staging(live)));
        // An escaped copy has its first word zeroed: in the slot itself until the copy is
        // written (restored before the block goes home).
        for (k, &(_, s)) in meta.iter().enumerate() {
            if plan.escape[k] {
                dma(slot_at(s), 4).fill(0);
            }
            writes.push((plan.copies[k], slot_at(s)));
        }
        let result = self.write_all(writes);
        for (k, &(_, s)) in meta.iter().enumerate() {
            if plan.escape[k] {
                dma(slot_at(s), 4).copy_from_slice(&ext2::journal::MAGIC.to_be_bytes());
            }
        }
        result?;
        // Each step on the medium before the next (a disk's cache may reorder writes).
        self.barrier()?;
        dma(staging(0), BLOCK).copy_from_slice(&plan.commit.1);
        self.write_all(alloc::vec![(plan.commit.0, staging(0))])?;
        self.barrier()?;
        self.write_all(meta.iter().map(|&(b, s)| (b, slot_at(s))).collect())?;
        self.barrier()?;
        dma(staging(0), BLOCK).copy_from_slice(&plan.empty.1);
        self.write_all(alloc::vec![(plan.empty.0, staging(0))])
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
        // reading ahead never pushes modified metadata out (a small cache read 32
        // blocks ahead with 8 of its 32 slots changed metadata).
        count = count.min((self.slots() - self.meta_dirty()).max(1) as u64);
        self.last_miss = n + count - 1;
        let slots = self.victims(count as usize);
        if slots.iter().any(|&s| self.dirty[s] == Dirty::Meta) {
            // Only modified metadata left: one request changed most of the cache (`fs` commits
            // between requests at a quarter). The transaction holds a request half done, and the
            // file system's counts lag (`e2fsck` fixes both).
            eprintln!("fs: the cache is full of changed metadata: committed in a request");
            self.flush()?;
        } else if slots.iter().any(|&s| self.dirty[s] == Dirty::Data) {
            // File data may go home any time (ordered mode: before the metadata).
            self.flush_data()?;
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

/// ADR-62: the one cache of the disk, shared by the data file system and the
/// system slot (`fs` runs one request at a time: no borrow outlives a call).
pub type Shared = alloc::rc::Rc<core::cell::RefCell<Cache>>;

/// A file system's blocks in the shared cache: block `n` is the cache's `offset + n`, below
/// `len`. The cache's blocks start at the data partition (offset 0, its journal's numbering);
/// a system slot comes after it. A read-only view never marks a block dirty: its file system
/// is wrapped in `vfs::ReadOnly`, which refuses every change before it reaches here.
pub struct View {
    pub cache: Shared,
    offset: u64,
    len: u64,
    writable: bool,
}

impl View {
    pub fn new(cache: Shared, offset: u64, len: u64, writable: bool) -> View {
        View {
            cache,
            offset,
            len,
            writable,
        }
    }
}

impl ext2::Blocks for View {
    fn get(&mut self, n: u64) -> Result<&mut [u8], ext2::Error> {
        let mut cache = self.cache.borrow_mut();
        if n >= self.len || self.offset + n >= cache.len {
            return Err(ext2::Error::Corrupt);
        }
        let s = cache
            .get_block(self.offset + n)
            .map_err(|_| ext2::Error::Io)?;
        // The slot is DMA memory, not the cache's: valid until the next `get` (as `Blocks`
        // promises), whatever borrows the cache in between.
        Ok(dma(slot_at(s), BLOCK))
    }

    fn dirty(&mut self, n: u64) {
        if self.writable {
            self.cache.borrow_mut().mark(self.offset + n, Dirty::Meta);
        }
    }

    fn dirty_data(&mut self, n: u64) {
        if self.writable {
            self.cache.borrow_mut().mark(self.offset + n, Dirty::Data);
        }
    }

    fn journal(&mut self, journal: ext2::journal::Journal) {
        if self.writable {
            self.cache.borrow_mut().journal = Some(journal);
        }
    }
}

impl Cache {
    fn mark(&mut self, n: u64, kind: Dirty) {
        if let Some(&s) = self.map.get(&n) {
            if self.dirty[s] == Dirty::Clean {
                self.dirty_count += 1;
            }
            self.dirty[s] = kind;
        }
    }
}
