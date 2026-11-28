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

/// A slot of `init`'s root CNode: 2^15 of them, so 16 bits do, which keeps `Meta`
/// at 16 bytes (32,768 of them in the 512 KiB 16,384 took before).
pub type Slot = u16;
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

/// 16 bytes a slot (`init` keeps one per slot of its root CNode).
#[derive(Debug, Clone, Copy)]
pub struct Meta {
    next: Slot,
    prev: Slot,
    parent: Slot,
    /// The other half of the split that made this piece (`NIL` for a root untyped).
    buddy: Slot,
    /// The physical address, in 16-byte units for RAM (pieces go down to 16 bytes; up to
    /// 64 GiB) and in pages for device memory (never split below a page; up to 16 TiB).
    addr: u32,
    bits: u8,
    owner: Owner,
    kind: u8,
    /// `State`, and bit 7: device memory.
    tag: u8,
}

const DEVICE: u8 = 0x80;

impl Meta {
    /// All-zero value for `static` storage (lands in .bss); `Allocator::new` resets it.
    pub const ZEROED: Meta = Meta {
        next: 0,
        prev: 0,
        parent: 0,
        buddy: 0,
        addr: 0,
        bits: 0,
        owner: 0,
        kind: 0,
        tag: State::Reserved as u8,
    };

    pub const EMPTY: Meta = Meta {
        next: NIL,
        prev: NIL,
        parent: NIL,
        buddy: NIL,
        addr: 0,
        bits: 0,
        owner: 0,
        kind: 0,
        tag: State::Reserved as u8,
    };

    fn state(&self) -> State {
        match self.tag & !DEVICE {
            1 => State::FreeSlot,
            2 => State::FreeUntyped,
            3 => State::Parent,
            4 => State::Object,
            5 => State::Copy,
            _ => State::Reserved,
        }
    }

    fn set_state(&mut self, state: State) {
        self.tag = (self.tag & DEVICE) | state as u8;
    }

    fn device(&self) -> bool {
        self.tag & DEVICE != 0
    }

    fn paddr(&self) -> u64 {
        (self.addr as u64) << if self.device() { 12 } else { MIN_UNTYPED_BITS }
    }

    /// Where a piece of `bits` at `paddr` lies, and whether it is device memory.
    fn set_place(&mut self, paddr: u64, device: bool) {
        let shift = if device { 12 } else { MIN_UNTYPED_BITS };
        debug_assert!(
            paddr >> shift <= u32::MAX as u64,
            "physical address beyond Meta's range"
        );
        self.addr = (paddr >> shift) as u32;
        self.tag = (self.tag & !DEVICE) | if device { DEVICE } else { 0 };
    }
}

#[test]
fn meta_is_16_bytes() {
    assert_eq!(core::mem::size_of::<Meta>(), 16);
}

#[derive(Debug, Clone, Copy)]
pub struct OwnerStats {
    /// RAM bytes held (device memory is not charged).
    pub used: u64,
    pub limit: u64,
    pub objects: u32,
    /// Cap copies it holds (`alloc_copy`): slots without RAM (counted, so that a
    /// leak check sees a live process's new copies as its own).
    pub copies: u32,
    /// A program (ADR-39): it may not take RAM or CSlots from the reserve, nor more
    /// than its share of the rest (`ipc::within_share`).
    pub guarded: Option<Guard>,
    head: Slot,
}

/// Who a program is, for its share (`ipc::within_share`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Guard {
    pub uid: u32,
    /// Started by `svcd` (`sshd`...): may take the programs' last eighth.
    pub daemon: bool,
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
    /// RAM and CSlots no guarded owner may take (`set_reserve`).
    reserve_ram: u64,
    reserve_slots: usize,
    /// Free halves were left unmerged while slots were plenty (`reclaim`).
    stale: bool,
    /// Kept as owners change (`change_owner`), so that `within_reserve`, run for every frame a
    /// program gets, needs no pass over the owners: RAM held by guarded owners, and what the
    /// unguarded owners with a limit may still take.
    guarded_used: u64,
    service_room: u64,
}

/// CSlots one allocation may need beyond its own: a split per size class at most.
const SPLIT_SLOTS: usize = 2 * CLASSES;

impl<'m, K: Kernel> Allocator<'m, K> {
    /// `meta` needs one entry per slot of the root CNode.
    pub fn new(kernel: K, meta: &'m mut [Meta]) -> Self {
        meta.fill(Meta::EMPTY);
        let owner = OwnerStats {
            used: 0,
            limit: u64::MAX,
            objects: 0,
            copies: 0,
            guarded: None,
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
            reserve_ram: 0,
            reserve_slots: 0,
            stale: false,
            guarded_used: 0,
            service_room: 0,
        }
    }

    /// What `owner` adds to `guarded_used` and to `service_room`.
    fn shares_of(o: &OwnerStats) -> (u64, u64) {
        match o.guarded {
            Some(_) => (o.used, 0),
            None if o.limit != u64::MAX => (0, o.limit.saturating_sub(o.used)),
            None => (0, 0),
        }
    }

    /// Changes `owner` with `f`, keeping `guarded_used` and `service_room` right.
    fn change_owner(&mut self, owner: Owner, f: impl FnOnce(&mut OwnerStats)) {
        let o = &mut self.owners[owner as usize];
        let (used, room) = Self::shares_of(o);
        f(o);
        let (used2, room2) = Self::shares_of(o);
        self.guarded_used = self.guarded_used - used + used2;
        self.service_room = self.service_room - room + room2;
    }

    pub fn kernel(&mut self) -> &mut K {
        &mut self.kernel
    }

    pub fn add_free_slots(&mut self, slots: core::ops::Range<usize>) {
        for s in slots.rev() {
            self.meta[s].set_state(State::FreeSlot);
            self.push(List::Slots, s as Slot);
            self.slots_free += 1;
        }
    }

    pub fn add_untyped(&mut self, slot: Slot, paddr: u64, bits: usize, device: bool) {
        let m = &mut self.meta[slot as usize];
        m.bits = bits as u8;
        m.set_place(paddr, device);
        self.push_untyped(slot);
    }

    /// Merge free halves only while fewer than `slots` CSlots are free (default: always).
    pub fn set_merge_below(&mut self, slots: usize) {
        self.merge_below = slots;
    }

    pub fn set_limit(&mut self, owner: Owner, bytes: u64) {
        self.change_owner(owner, |o| o.limit = bytes);
    }

    /// `Some(guard)`: `owner` is a program, kept out of the reserve and to its share.
    pub fn set_guarded(&mut self, owner: Owner, guarded: Option<Guard>) {
        self.change_owner(owner, |o| o.guarded = guarded);
    }

    /// RAM (beyond what unguarded owners' limits still allow them: `reserved_ram`) and CSlots
    /// that guarded owners can never take.
    pub fn set_reserve(&mut self, ram: u64, slots: usize) {
        (self.reserve_ram, self.reserve_slots) = (ram, slots);
    }

    /// RAM kept from guarded owners: the fixed reserve, plus what each unguarded owner with a
    /// limit (a service) may still take. So a service can always reach its limit.
    pub fn reserved_ram(&self) -> u64 {
        self.reserve_ram.saturating_add(self.service_room)
    }

    /// Whether a guarded `owner` may take `bytes` of RAM and `slots` CSlots now (`admit`).
    fn within_reserve(&self, owner: Owner, bytes: u64, slots: usize) -> bool {
        let o = &self.owners[owner as usize];
        let Some(guard) = o.guarded else {
            return true;
        };
        // This runs for every frame a program gets: passes over the 256 owners here made
        // `spawn_exit_us` 10 % and `ls_first_line_us` 17 % slower. Root has no
        // user limit (`ipc::within_share`), so only other users' programs sum their user's.
        let by_uid = if guard.uid == 0 {
            o.used
        } else {
            self.owners
                .iter()
                .filter(|p| p.guarded.is_some_and(|g| g.uid == guard.uid))
                .map(|p| p.used)
                .sum()
        };
        let used = self.guarded_used;
        admit(
            Free {
                ram: self.ram_free,
                reserved: self.reserved_ram(),
                slots: self.slots_free,
                reserved_slots: self.reserve_slots,
            },
            Programs {
                used,
                by_owner: o.used,
                by_uid,
                guard,
            },
            bytes,
            slots,
        )
    }

    /// Tests: the running sums equal a pass over the owners.
    #[cfg(test)]
    pub(crate) fn check_sums(&self) {
        let (mut used, mut room) = (0, 0);
        for o in &self.owners {
            let (u, r) = Self::shares_of(o);
            (used, room) = (used + u, room + r);
        }
        assert_eq!((self.guarded_used, self.service_room), (used, room));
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

    /// Slots holding untyped pieces (free or split). pieces split off keep their
    /// slots (no merging), so a leak check counts them with the free ones: a device's first
    /// frames (a driver starting meanwhile) split device memory without leaking anything.
    pub fn slots_in_pieces(&self) -> usize {
        self.meta
            .iter()
            .filter(|m| matches!(m.state(), State::FreeUntyped | State::Parent))
            .count()
    }

    pub fn kind_count(&self, kind: usize) -> u32 {
        self.kinds[kind]
    }

    /// Physical address of an allocated object (frames: the address to give to DMA).
    pub fn paddr(&self, slot: Slot) -> Option<u64> {
        let m = self.meta.get(slot as usize)?;
        (m.state() == State::Object).then_some(m.paddr())
    }

    pub fn alloc_slot(&mut self) -> Result<Slot, Error> {
        let s = self.free_slots;
        if s == NIL {
            return Err(Error::OutOfSlots);
        }
        self.unlink(List::Slots, s);
        self.slots_free -= 1;
        self.meta[s as usize].set_state(State::Reserved);
        Ok(s)
    }

    /// Returns a slot from `alloc_slot`; the caller must have deleted its cap.
    pub fn free_slot(&mut self, slot: Slot) {
        let mut m = Meta::EMPTY;
        m.set_state(State::FreeSlot);
        self.meta[slot as usize] = m;
        self.push(List::Slots, slot);
        self.slots_free += 1;
    }

    /// An empty slot for a cap copy (minted endpoint, frame mapped twice, ...) that belongs to
    /// `owner`: `free`/`free_owner` delete the cap and return the slot. Costs no RAM.
    pub fn alloc_copy(&mut self, owner: Owner) -> Result<Slot, Error> {
        self.reclaim_if_short();
        if !self.within_reserve(owner, 0, 1) {
            return Err(Error::OutOfSlots);
        }
        let s = self.alloc_slot()?;
        let mut m = Meta {
            owner,
            ..Meta::EMPTY
        };
        m.set_state(State::Copy);
        self.meta[s as usize] = m;
        self.push(List::Owner(owner), s);
        self.owners[owner as usize].copies += 1;
        Ok(s)
    }

    /// Allocates a kernel object from RAM, charged to `owner`.
    /// `n` empty slots in a row for cap copies of `owner`, as `alloc_copy`'s; returns the first.
    /// one `untyped_retype` fills a row (`/bin/wasm`'s 320 frames: two calls instead
    /// of 320). `None` when no row is free; the caller then takes them one by one.
    pub fn alloc_copies(&mut self, owner: Owner, n: usize) -> Option<Slot> {
        self.reclaim_if_short();
        if n == 0 || !self.within_reserve(owner, 0, n) {
            return None;
        }
        let mut run = 0;
        let end = (0..self.meta.len()).find(|&s| {
            run = if self.meta[s].state() == State::FreeSlot {
                run + 1
            } else {
                0
            };
            run == n
        })?;
        let first = end + 1 - n;
        for s in first..=end {
            self.unlink(List::Slots, s as Slot);
            self.slots_free -= 1;
            let mut m = Meta {
                owner,
                ..Meta::EMPTY
            };
            m.set_state(State::Copy);
            self.meta[s] = m;
            self.push(List::Owner(owner), s as Slot);
            self.owners[owner as usize].copies += 1;
        }
        Some(first as Slot)
    }

    pub fn alloc(&mut self, owner: Owner, obj: K::Object) -> Result<Slot, Error> {
        self.reclaim_if_short();
        let bits = K::size_bits(obj).max(MIN_UNTYPED_BITS);
        let o = &self.owners[owner as usize];
        if o.used + (1 << bits) > o.limit || !self.within_reserve(owner, 1 << bits, SPLIT_SLOTS) {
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
        let covers = |m: &Meta| m.paddr() <= paddr && paddr < m.paddr() + (1 << m.bits);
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
        if m.state() == State::Copy {
            self.kernel.delete(slot).map_err(Error::Kernel)?;
            self.unlink(List::Owner(m.owner), slot);
            self.owners[m.owner as usize].copies -= 1;
            self.free_slot(slot);
            return Ok(());
        }
        if m.state() != State::Object {
            return Err(Error::NotAllocated);
        }
        self.kernel.revoke(m.parent).map_err(Error::Kernel)?;
        self.unlink(List::Owner(m.owner), slot);
        if !m.device() {
            let bytes = 1 << self.meta[m.parent as usize].bits;
            self.change_owner(m.owner, |o| o.used -= bytes);
        }
        self.owners[m.owner as usize].objects -= 1;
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
        p.set_state(State::Parent);
        let (paddr, device, piece_bits) = (p.paddr(), p.device(), p.bits);
        let kind = K::kind(obj);
        let mut m = Meta {
            parent: piece,
            bits: K::size_bits(obj) as u8,
            owner,
            kind: kind as u8,
            ..Meta::EMPTY
        };
        m.set_place(paddr, device);
        m.set_state(State::Object);
        self.meta[dest as usize] = m;
        self.push(List::Owner(owner), dest);
        if !device {
            self.change_owner(owner, |o| o.used += 1 << piece_bits);
        }
        self.owners[owner as usize].objects += 1;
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
        self.meta[piece as usize].set_state(State::Parent);
        for (s, buddy, paddr) in [(lo, hi, p.paddr()), (hi, lo, p.paddr() + (1 << half))] {
            let mut m = Meta {
                parent: piece,
                buddy,
                bits: half as u8,
                ..Meta::EMPTY
            };
            m.set_place(paddr, p.device());
            self.meta[s as usize] = m;
        }
        Ok((lo, hi))
    }

    /// Makes `s` a free untyped; merges it with its buddy (and on up) when that is free too.
    /// once slots run short, merges the free halves that were kept while they were
    /// plenty (freed then, they never merged later: the first WebAssembly module's run left
    /// about 470 slots in such halves, reused by later runs but never returned). Once per time
    /// below `merge_below`.
    fn reclaim_if_short(&mut self) {
        if !self.stale || self.slots_free >= self.merge_below {
            return;
        }
        self.stale = false;
        let keep = core::mem::replace(&mut self.merge_below, usize::MAX);
        for device in [false, true] {
            for bits in MIN_UNTYPED_BITS..CLASSES {
                let mut s = self.free_untyped[device as usize][bits];
                while s != NIL {
                    let Meta { buddy, next, .. } = self.meta[s as usize];
                    if buddy != NIL && self.meta[buddy as usize].state() == State::FreeUntyped {
                        // Merges up into larger classes, scanned later; this list changed.
                        self.unlink_untyped(s);
                        self.push_untyped(s);
                        s = self.free_untyped[device as usize][bits];
                    } else {
                        s = next;
                    }
                }
            }
        }
        self.merge_below = keep;
    }

    fn push_untyped(&mut self, s: Slot) {
        let Meta { parent, buddy, .. } = self.meta[s as usize];
        let buddy_free = buddy != NIL && self.meta[buddy as usize].state() == State::FreeUntyped;
        if buddy_free && self.slots_free >= self.merge_below {
            self.stale = true;
        }
        if buddy_free && self.slots_free < self.merge_below {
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
        m.set_state(State::FreeUntyped);
        let (device, bits) = (m.device(), m.bits as usize);
        if !device {
            self.ram_free += 1 << bits;
        }
        self.push(List::Untyped { device, bits }, s);
    }

    fn unlink_untyped(&mut self, s: Slot) {
        let m = self.meta[s as usize];
        if !m.device() {
            self.ram_free -= 1 << m.bits;
        }
        self.unlink(
            List::Untyped {
                device: m.device(),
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

/// What is free, and what of it is kept from programs (`Allocator::reserved_ram`, the CSlot
/// reserve).
#[derive(Clone, Copy)]
pub struct Free {
    pub ram: u64,
    pub reserved: u64,
    pub slots: usize,
    pub reserved_slots: usize,
}

/// RAM held by all programs, by one, and by its user's; who that one is.
#[derive(Clone, Copy)]
pub struct Programs {
    pub used: u64,
    pub by_owner: u64,
    pub by_uid: u64,
    pub guard: Guard,
}

/// ADR-39: whether a program may take `bytes` of RAM and `slots` CSlots. Never from
/// the reserve, and within its share (`ipc::within_share`) of the programs' RAM: what they
/// hold plus what is free beyond the reserve. Proven with Kani (`proofs` below).
pub fn admit(free: Free, p: Programs, bytes: u64, slots: usize) -> bool {
    // Checked sums: one that overflows is refused (Kani found saturating ones wrong).
    let room = free
        .reserved
        .checked_add(bytes)
        .is_some_and(|need| free.ram >= need)
        && free
            .reserved_slots
            .checked_add(slots)
            .is_some_and(|need| free.slots >= need);
    let Some(total) = p.used.checked_add(free.ram.saturating_sub(free.reserved)) else {
        return false;
    };
    room && ipc::within_share(
        total,
        p.used,
        p.by_owner,
        p.by_uid,
        p.guard.uid as u64,
        p.guard.daemon,
        bytes,
    )
}

/// `cargo kani -p resource`: for every input, an admitted request leaves the reserve whole
/// and stays within the program's share.
#[cfg(kani)]
mod proofs {
    use super::*;

    #[kani::proof]
    fn admitted_requests_keep_the_reserve() {
        let free = Free {
            ram: kani::any(),
            reserved: kani::any(),
            slots: kani::any(),
            reserved_slots: kani::any(),
        };
        let p = Programs {
            used: kani::any(),
            by_owner: kani::any(),
            by_uid: kani::any(),
            guard: Guard {
                uid: kani::any(),
                daemon: kani::any(),
            },
        };
        // What any state of the allocator satisfies.
        kani::assume(p.by_owner <= p.by_uid && p.by_uid <= p.used);
        let (bytes, slots): (u64, usize) = (kani::any(), kani::any());
        if admit(free, p, bytes, slots) {
            // The reserve is still free afterwards.
            assert!(free.ram - bytes >= free.reserved);
            assert!(free.slots - slots >= free.reserved_slots);
            // Within the share of the programs' RAM.
            let total = p.used + (free.ram - free.reserved);
            assert!(p.used + bytes <= total);
            if p.guard.daemon {
                assert!(p.by_owner + bytes <= total.div_ceil(2));
            } else {
                assert!(p.by_owner + bytes <= total.div_ceil(4));
                if p.guard.uid != 0 {
                    assert!(p.by_uid + bytes <= total.div_ceil(2));
                }
                // The daemons' eighth is left.
                assert!(total - (p.used + bytes) >= total / 8);
            }
        }
    }
}

#[cfg(test)]
mod tests;
