//! Kernel object and CSlot allocator for `init`.
//!
//! Memory comes from seL4 untyped caps, split in halves (buddy style) down to the size of the
//! object. Each object is the only child of its untyped piece, so freeing it is a revoke of the
//! piece, after which seL4 resets the piece and it can be reused. When both halves of a split
//! are free again and CSlots run short, they are merged back (a revoke of their parent), so
//! splits cannot use up `init`'s CNode. With slots to spare, split pieces are kept
//! for the next allocation of their size, which is much faster.
//!
//! All bookkeeping lives in a caller-provided `[Meta]` (one entry per CSlot of the root CNode):
//! lists are linked through it, so this crate never touches the heap. That lets the heap itself
//! grow by allocating frames here (ADR-12, `init` heap).
#![no_std]

pub type Slot = u32;
pub type Owner = u8;

/// Every `Owner` value is valid: `init` gives one to each process.
pub const MAX_OWNERS: usize = 256;
pub const KINDS: usize = 16;
/// `seL4_MinUntypedBits`.
pub const MIN_UNTYPED_BITS: usize = 4;
const CLASSES: usize = 64;
const NIL: Slot = Slot::MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// No free memory of this size, or the owner's pool limit is reached.
    OutOfMemory,
    OutOfSlots,
    /// No device untyped covers the requested physical address.
    NoDeviceMemory,
    /// The physical address is not aligned to the object size.
    Unaligned,
    /// The slot does not hold an object allocated here.
    NotAllocated,
    /// A kernel invocation failed with this `seL4_Error` code.
    Kernel(u32),
}

/// The kernel operations the allocator needs; implemented over seL4 in `init`, mocked in tests.
pub trait Kernel {
    type Object: Copy;
    fn size_bits(obj: Self::Object) -> usize;
    /// Small index (< `KINDS`) used for per-kind statistics.
    fn kind(obj: Self::Object) -> usize;
    fn untyped(size_bits: usize) -> Self::Object;
    /// Retypes one `obj` from `untyped` into the empty slot `dest`.
    fn retype(&mut self, untyped: Slot, obj: Self::Object, dest: Slot) -> Result<(), u32>;
    /// Deletes every cap derived from `slot`, leaving `slot` itself in place.
    fn revoke(&mut self, slot: Slot) -> Result<(), u32>;
    /// Deletes the cap in `slot` (a no-op if it is already empty).
    fn delete(&mut self, slot: Slot) -> Result<(), u32>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum State {
    /// Not managed here (boot caps, used slots).
    Reserved = 0,
    FreeSlot,
    FreeUntyped,
    /// Untyped with children: split into halves, or holding one object.
    Parent,
    Object,
    /// A slot holding a copy of some cap (e.g. a frame mapped a second time), owned so that
    /// `free_owner` deletes it.
    Copy,
}

#[derive(Debug, Clone, Copy)]
pub struct Meta {
    next: Slot,
    prev: Slot,
    parent: Slot,
    /// The other half of the split that made this piece (`NIL` for a root untyped).
    buddy: Slot,
    paddr: u64,
    bits: u8,
    owner: Owner,
    kind: u8,
    device: bool,
    state: State,
}

impl Meta {
    /// All-zero value for `static` storage (lands in .bss); `Allocator::new` resets it.
    pub const ZEROED: Meta = Meta {
        next: 0,
        prev: 0,
        parent: 0,
        buddy: 0,
        paddr: 0,
        bits: 0,
        owner: 0,
        kind: 0,
        device: false,
        state: State::Reserved,
    };

    pub const EMPTY: Meta = Meta {
        next: NIL,
        prev: NIL,
        parent: NIL,
        buddy: NIL,
        paddr: 0,
        bits: 0,
        owner: 0,
        kind: 0,
        device: false,
        state: State::Reserved,
    };
}

#[derive(Debug, Clone, Copy)]
pub struct OwnerStats {
    /// RAM bytes held (device memory is not charged).
    pub used: u64,
    pub limit: u64,
    pub objects: u32,
    head: Slot,
}

#[derive(Clone, Copy)]
enum List {
    Slots,
    Untyped { device: bool, bits: usize },
    Owner(Owner),
}

pub struct Allocator<'m, K: Kernel> {
    kernel: K,
    meta: &'m mut [Meta],
    free_slots: Slot,
    slots_free: usize,
    free_untyped: [[Slot; CLASSES]; 2],
    owners: [OwnerStats; MAX_OWNERS],
    kinds: [u32; KINDS],
    ram_free: u64,
    /// Free halves merge back while fewer slots than this are free.
    merge_below: usize,
}

impl<'m, K: Kernel> Allocator<'m, K> {
    /// `meta` needs one entry per slot of the root CNode.
    pub fn new(kernel: K, meta: &'m mut [Meta]) -> Self {
        meta.fill(Meta::EMPTY);
        let owner = OwnerStats {
            used: 0,
            limit: u64::MAX,
            objects: 0,
            head: NIL,
        };
        Self {
            kernel,
            meta,
            free_slots: NIL,
            slots_free: 0,
            free_untyped: [[NIL; CLASSES]; 2],
            owners: [owner; MAX_OWNERS],
            kinds: [0; KINDS],
            ram_free: 0,
            merge_below: usize::MAX,
        }
    }

    pub fn kernel(&mut self) -> &mut K {
        &mut self.kernel
    }

    pub fn add_free_slots(&mut self, slots: core::ops::Range<usize>) {
        for s in slots.rev() {
            self.meta[s].state = State::FreeSlot;
            self.push(List::Slots, s as Slot);
            self.slots_free += 1;
        }
    }

    pub fn add_untyped(&mut self, slot: Slot, paddr: u64, bits: usize, device: bool) {
        let m = &mut self.meta[slot as usize];
        (m.paddr, m.bits, m.device) = (paddr, bits as u8, device);
        self.push_untyped(slot);
    }

    /// Merge free halves only while fewer than `slots` CSlots are free (default: always).
    pub fn set_merge_below(&mut self, slots: usize) {
        self.merge_below = slots;
    }

    pub fn set_limit(&mut self, owner: Owner, bytes: u64) {
        self.owners[owner as usize].limit = bytes;
    }

    pub fn owner(&self, owner: Owner) -> OwnerStats {
        self.owners[owner as usize]
    }

    pub fn ram_free(&self) -> u64 {
        self.ram_free
    }

    /// Free CSlots (for leak checks: untyped pieces from splits also hold slots).
    pub fn slots_free(&self) -> usize {
        self.slots_free
    }

    pub fn kind_count(&self, kind: usize) -> u32 {
        self.kinds[kind]
    }

    /// Physical address of an allocated object (frames: the address to give to DMA).
    pub fn paddr(&self, slot: Slot) -> Option<u64> {
        let m = self.meta.get(slot as usize)?;
        (m.state == State::Object).then_some(m.paddr)
    }

    pub fn alloc_slot(&mut self) -> Result<Slot, Error> {
        let s = self.free_slots;
        if s == NIL {
            return Err(Error::OutOfSlots);
        }
        self.unlink(List::Slots, s);
        self.slots_free -= 1;
        self.meta[s as usize].state = State::Reserved;
        Ok(s)
    }

    /// Returns a slot from `alloc_slot`; the caller must have deleted its cap.
    pub fn free_slot(&mut self, slot: Slot) {
        self.meta[slot as usize] = Meta {
            state: State::FreeSlot,
            ..Meta::EMPTY
        };
        self.push(List::Slots, slot);
        self.slots_free += 1;
    }

    /// An empty slot for a cap copy (minted endpoint, frame mapped twice, ...) that belongs to
    /// `owner`: `free`/`free_owner` delete the cap and return the slot. Costs no RAM.
    pub fn alloc_copy(&mut self, owner: Owner) -> Result<Slot, Error> {
        let s = self.alloc_slot()?;
        self.meta[s as usize] = Meta {
            owner,
            state: State::Copy,
            ..Meta::EMPTY
        };
        self.push(List::Owner(owner), s);
        Ok(s)
    }

    /// Allocates a kernel object from RAM, charged to `owner`.
    pub fn alloc(&mut self, owner: Owner, obj: K::Object) -> Result<Slot, Error> {
        let bits = K::size_bits(obj).max(MIN_UNTYPED_BITS);
        let o = &self.owners[owner as usize];
        if o.used + (1 << bits) > o.limit {
            return Err(Error::OutOfMemory);
        }
        let piece = self.take_untyped(bits, false)?;
        self.place(owner, obj, piece)
    }

    /// Allocates an object (normally a frame) at exactly `paddr` from device memory.
    pub fn alloc_device(
        &mut self,
        owner: Owner,
        obj: K::Object,
        paddr: u64,
    ) -> Result<Slot, Error> {
        let bits = K::size_bits(obj).max(MIN_UNTYPED_BITS);
        if paddr & ((1 << bits) - 1) != 0 {
            return Err(Error::Unaligned);
        }
        let covers = |m: &Meta| m.paddr <= paddr && paddr < m.paddr + (1 << m.bits);
        let mut piece = (bits..CLASSES)
            .find_map(|b| {
                self.iter(List::Untyped {
                    device: true,
                    bits: b,
                })
                .find(|&s| covers(&self.meta[s as usize]))
            })
            .ok_or(Error::NoDeviceMemory)?;
        self.unlink_untyped(piece);
        while (self.meta[piece as usize].bits as usize) > bits {
            let (lo, hi) = self
                .split(piece)
                .inspect_err(|_| self.push_untyped(piece))?;
            let (keep, spare) = if covers(&self.meta[lo as usize]) {
                (lo, hi)
            } else {
                (hi, lo)
            };
            self.push_untyped(spare);
            piece = keep;
        }
        self.place(owner, obj, piece)
    }

    /// Frees an object from `alloc`/`alloc_device`, deleting all caps derived from it.
    pub fn free(&mut self, slot: Slot) -> Result<(), Error> {
        let m = *self.meta.get(slot as usize).ok_or(Error::NotAllocated)?;
        if m.state == State::Copy {
            self.kernel.delete(slot).map_err(Error::Kernel)?;
            self.unlink(List::Owner(m.owner), slot);
            self.free_slot(slot);
            return Ok(());
        }
        if m.state != State::Object {
            return Err(Error::NotAllocated);
        }
        self.kernel.revoke(m.parent).map_err(Error::Kernel)?;
        self.unlink(List::Owner(m.owner), slot);
        let o = &mut self.owners[m.owner as usize];
        if !m.device {
            o.used -= 1 << self.meta[m.parent as usize].bits;
        }
        o.objects -= 1;
        self.kinds[m.kind as usize] -= 1;
        self.free_slot(slot);
        self.push_untyped(m.parent);
        Ok(())
    }

    /// Frees everything `owner` holds (e.g. when a process exits).
    pub fn free_owner(&mut self, owner: Owner) -> Result<(), Error> {
        loop {
            match self.owners[owner as usize].head {
                NIL => return Ok(()),
                s => self.free(s)?,
            }
        }
    }

    fn place(&mut self, owner: Owner, obj: K::Object, piece: Slot) -> Result<Slot, Error> {
        let dest = self
            .alloc_slot()
            .inspect_err(|_| self.push_untyped(piece))?;
        if let Err(e) = self.kernel.retype(piece, obj, dest) {
            self.free_slot(dest);
            self.push_untyped(piece);
            return Err(Error::Kernel(e));
        }
        let p = &mut self.meta[piece as usize];
        p.state = State::Parent;
        let (paddr, device, piece_bits) = (p.paddr, p.device, p.bits);
        let kind = K::kind(obj);
        self.meta[dest as usize] = Meta {
            parent: piece,
            paddr,
            bits: K::size_bits(obj) as u8,
            owner,
            kind: kind as u8,
            device,
            state: State::Object,
            ..Meta::EMPTY
        };
        self.push(List::Owner(owner), dest);
        let o = &mut self.owners[owner as usize];
        if !device {
            o.used += 1 << piece_bits;
        }
        o.objects += 1;
        self.kinds[kind] += 1;
        Ok(dest)
    }

    /// Takes a free RAM/device untyped of exactly `bits`, splitting a larger one if needed.
    fn take_untyped(&mut self, bits: usize, device: bool) -> Result<Slot, Error> {
        let found = (bits..CLASSES)
            .find(|&b| self.free_untyped[device as usize][b] != NIL)
            .ok_or(Error::OutOfMemory)?;
        let mut piece = self.free_untyped[device as usize][found];
        self.unlink_untyped(piece);
        for _ in bits..found {
            let (lo, hi) = self
                .split(piece)
                .inspect_err(|_| self.push_untyped(piece))?;
            self.push_untyped(hi);
            piece = lo;
        }
        Ok(piece)
    }

    /// Splits a free (unlinked) untyped into two halves.
    fn split(&mut self, piece: Slot) -> Result<(Slot, Slot), Error> {
        let p = self.meta[piece as usize];
        let half = p.bits as usize - 1;
        if half < MIN_UNTYPED_BITS {
            return Err(Error::OutOfMemory);
        }
        let lo = self.alloc_slot()?;
        let hi = self.alloc_slot().inspect_err(|_| self.free_slot(lo))?;
        let mut retype = |dest| self.kernel.retype(piece, K::untyped(half), dest);
        if let Err(e) = retype(lo).and_then(|()| retype(hi)) {
            let _ = self.kernel.revoke(piece);
            self.free_slot(lo);
            self.free_slot(hi);
            return Err(Error::Kernel(e));
        }
        self.meta[piece as usize].state = State::Parent;
        for (s, buddy, paddr) in [(lo, hi, p.paddr), (hi, lo, p.paddr + (1 << half))] {
            self.meta[s as usize] = Meta {
                parent: piece,
                buddy,
                paddr,
                bits: half as u8,
                device: p.device,
                ..Meta::EMPTY
            };
        }
        Ok((lo, hi))
    }

    /// Makes `s` a free untyped; merges it with its buddy (and on up) when that is free too.
    fn push_untyped(&mut self, s: Slot) {
        let Meta { parent, buddy, .. } = self.meta[s as usize];
        if buddy != NIL
            && self.slots_free < self.merge_below
            && self.meta[buddy as usize].state == State::FreeUntyped
        {
            self.unlink_untyped(buddy);
            // Neither half has children, so this deletes just the two halves.
            if self.kernel.revoke(parent).is_ok() {
                self.free_slot(s);
                self.free_slot(buddy);
                return self.push_untyped(parent);
            }
            self.push_free(buddy);
        }
        self.push_free(s);
    }

    fn push_free(&mut self, s: Slot) {
        let m = &mut self.meta[s as usize];
        m.state = State::FreeUntyped;
        let (device, bits) = (m.device, m.bits as usize);
        if !device {
            self.ram_free += 1 << bits;
        }
        self.push(List::Untyped { device, bits }, s);
    }

    fn unlink_untyped(&mut self, s: Slot) {
        let m = self.meta[s as usize];
        if !m.device {
            self.ram_free -= 1 << m.bits;
        }
        self.unlink(
            List::Untyped {
                device: m.device,
                bits: m.bits as usize,
            },
            s,
        );
    }

    fn head(&mut self, list: List) -> &mut Slot {
        match list {
            List::Slots => &mut self.free_slots,
            List::Untyped { device, bits } => &mut self.free_untyped[device as usize][bits],
            List::Owner(o) => &mut self.owners[o as usize].head,
        }
    }

    fn push(&mut self, list: List, s: Slot) {
        let head = *self.head(list);
        (self.meta[s as usize].next, self.meta[s as usize].prev) = (head, NIL);
        if head != NIL {
            self.meta[head as usize].prev = s;
        }
        *self.head(list) = s;
    }

    fn unlink(&mut self, list: List, s: Slot) {
        let Meta { next, prev, .. } = self.meta[s as usize];
        if prev == NIL {
            *self.head(list) = next;
        } else {
            self.meta[prev as usize].next = next;
        }
        if next != NIL {
            self.meta[next as usize].prev = prev;
        }
    }

    fn iter(&self, list: List) -> impl Iterator<Item = Slot> + '_ {
        let head = match list {
            List::Slots => self.free_slots,
            List::Untyped { device, bits } => self.free_untyped[device as usize][bits],
            List::Owner(o) => self.owners[o as usize].head,
        };
        core::iter::successors(Some(head).filter(|&s| s != NIL), |&s| {
            Some(self.meta[s as usize].next).filter(|&n| n != NIL)
        })
    }
}

#[cfg(test)]
mod tests;
