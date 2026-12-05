//! `sysinit`'s allocator (ADR-54): every object comes from `init`, charged to the process it is
//! for (a server `sysinit` made, or `sysinit` itself: `ROOT`), with a copy in a slot of
//! `sysinit`'s CNode. When a server ends, `init` frees its objects, which revokes those copies;
//! `sysinit` then frees the slots it used for that server (`end_owner`).

use alloc::vec::Vec;
use core::cell::RefCell;

use abi::sysinit as s;
use caps::{Alloc, abs};
use resource::{Error, Owner, Slot};

/// `sysinit` itself (its own index is asked from `init`'s replies).
pub const ROOT: Owner = Owner::MAX;
/// The physical address in `OBJ_NEW`'s and `OBJ_PIECE`'s replies (the handle is above).
const PA: u64 = (1 << 48) - 1;

pub struct Remote {
    /// Its own process index.
    pub me: usize,
    next: usize,
    free: Vec<Slot>,
    /// The slots used for each owner, and the physical address of objects that have one.
    owned: Vec<Vec<Slot>>,
    paddrs: Vec<(Slot, u64)>,
    /// `init`'s handles (`OBJ_FREE`) of objects charged to `sysinit`: the slots they fill.
    handles: Vec<(u64, Vec<Slot>)>,
    /// What each `dmaguard` window holds (`sysinit`'s, freed when the window is dropped).
    pub windows: Vec<Vec<Slot>>,
}

struct Global(RefCell<Option<Remote>>);
// SAFETY: sysinit is single-threaded.
unsafe impl Sync for Global {}
static RES: Global = Global(RefCell::new(None));

pub fn init(me: usize) {
    *RES.0.borrow_mut() = Some(Remote {
        me,
        next: s::FREE_FIRST,
        free: Vec::new(),
        owned: (0..=Owner::MAX as usize).map(|_| Vec::new()).collect(),
        paddrs: Vec::new(),
        handles: Vec::new(),
        windows: (0..abi::dmaguard::DRIVERS).map(|_| Vec::new()).collect(),
    });
}

/// Runs `f` with the allocator.
pub fn with<R>(f: impl FnOnce(&mut Remote) -> R) -> R {
    f(RES.0.borrow_mut().as_mut().expect("res::init not called"))
}

fn call(op: u64, offset: u64, len: u64) -> Result<u64, Error> {
    libos::Handle::from_slot(abi::CAP_INIT)
        .call(ipc::Op::Control, op, offset, len)
        .map_err(|e| match e {
            libos::Error::NoMemory => Error::OutOfMemory,
            _ => Error::Kernel(0),
        })
}

/// What `init` needs to name an owner: a process index, or `SELF` for `sysinit`.
fn index(_r: &Remote, owner: Owner) -> u64 {
    if owner == ROOT {
        abi::sysinit::SELF
    } else {
        owner as u64
    }
}

fn encode(obj: sel4::ObjectBlueprint) -> Result<u64, Error> {
    use sel4::ObjectBlueprint as B;
    // Frames only: init makes every other object sysinit's servers need.
    match obj {
        B::Arch(sel4::ObjectBlueprintArch::SmallPage) => Ok(s::OBJ_FRAME),
        B::Arch(sel4::ObjectBlueprintArch::LargePage) => Ok(s::OBJ_LARGE_PAGE),
        _ => Err(Error::Kernel(0)),
    }
}

impl Remote {
    fn slot(&mut self) -> Result<Slot, Error> {
        if let Some(s) = self.free.pop() {
            return Ok(s);
        }
        if self.next >= 1 << s::CNODE_BITS {
            return Err(Error::OutOfSlots);
        }
        self.next += 1;
        Ok((self.next - 1) as Slot)
    }

    fn keep(&mut self, owner: Owner, slot: Slot, pa: u64) {
        self.owned[owner as usize].push(slot);
        if pa != 0 {
            self.paddrs.push((slot, pa));
        }
    }

    pub fn alloc_device(
        &mut self,
        owner: Owner,
        _obj: sel4::ObjectBlueprint,
        paddr: u64,
    ) -> Result<Slot, Error> {
        let slot = self.slot()?;
        let who = index(self, owner);
        let reply = call(abi::init::OBJ_DEVICE, paddr, who << 32 | slot as u64)
            .inspect_err(|_| self.free.push(slot))?;
        self.keep(owner, slot, paddr);
        if owner == ROOT {
            self.handles.push((reply >> 48, alloc::vec![slot]));
        }
        Ok(slot)
    }

    /// The IRQ handler of GIC interrupt `spi` (`init` keeps the original).
    pub fn irq(&mut self, spi: usize) -> Result<Slot, Error> {
        let slot = self.slot()?;
        call(abi::init::OBJ_IRQ, spi as u64, slot as u64).inspect_err(|_| self.free.push(slot))?;
        self.keep(ROOT, slot, 0);
        Ok(slot)
    }

    /// `pages` frames of one physically contiguous piece; returns them and the piece's address.
    pub fn piece(
        &mut self,
        owner: Owner,
        pages: usize,
        large: bool,
    ) -> Result<(Vec<Slot>, u64), Error> {
        // Freed slots first: taking new ones each time used up the CNode after ~60 driver
        // restarts (chaos 8, run 2).
        let reused = take_run(&mut self.free, pages);
        let first = reused.unwrap_or(self.next);
        if reused.is_none() && first + pages > 1 << s::CNODE_BITS {
            return Err(Error::OutOfSlots);
        }
        let who = index(self, owner);
        let large = if large { 1 << 63 } else { 0 };
        let reply = call(
            abi::init::OBJ_PIECE,
            who,
            large | (pages as u64) << 32 | first as u64,
        )
        .inspect_err(|_| {
            if reused.is_some() {
                self.free.extend((first..first + pages).map(|s| s as Slot));
            }
        })?;
        let pa = reply & PA;
        if reused.is_none() {
            self.next += pages;
        }
        let frames: Vec<Slot> = (first..first + pages).map(|s| s as Slot).collect();
        let step = if large != 0 { 2 << 20 } else { 4096 };
        for (k, &f) in frames.iter().enumerate() {
            self.keep(owner, f, pa + k as u64 * step);
        }
        if owner == ROOT {
            self.handles.push((reply >> 48, frames.clone()));
        }
        Ok((frames, pa))
    }

    /// Frees an object charged to `sysinit` itself (a piece: given any of its frames).
    pub fn free_object(&mut self, slot: Slot) -> Result<(), Error> {
        let Some(k) = self.handles.iter().position(|h| h.1.contains(&slot)) else {
            return Alloc::free(self, slot);
        };
        let (handle, slots) = self.handles.swap_remove(k);
        call(abi::init::OBJ_FREE, handle, 0)?;
        for s in slots {
            Alloc::free(self, s)?;
        }
        Ok(())
    }

    /// A fault endpoint for server `index`'s threads.
    pub fn fault(&mut self, owner: Owner) -> Result<Slot, Error> {
        let slot = self.slot()?;
        call(abi::init::OBJ_FAULT, owner as u64, slot as u64)
            .inspect_err(|_| self.free.push(slot))?;
        self.keep(owner, slot, 0);
        Ok(slot)
    }

    pub fn paddr(&self, slot: Slot) -> Option<u64> {
        self.paddrs.iter().find(|p| p.0 == slot).map(|p| p.1)
    }

    /// A server ended: `init` freed its objects (and so these copies); the slots are free again.
    pub fn end_owner(&mut self, owner: Owner) {
        for slot in core::mem::take(&mut self.owned[owner as usize]) {
            let _ = abs(slot).delete();
            self.paddrs.retain(|p| p.0 != slot);
            self.free.push(slot);
        }
    }
}

impl Alloc for Remote {
    fn table(
        &mut self,
        owner: Owner,
        _vspace: sel4::cap::VSpace,
        vaddr: usize,
    ) -> Result<(), Error> {
        call(abi::init::OBJ_PT, index(self, owner), vaddr as u64).map(drop)
    }

    fn alloc(&mut self, owner: Owner, obj: sel4::ObjectBlueprint) -> Result<Slot, Error> {
        let slot = self.slot()?;
        let what = s::obj(encode(obj)?, index(self, owner));
        let reply =
            call(abi::init::OBJ_NEW, what, slot as u64).inspect_err(|_| self.free.push(slot))?;
        self.keep(owner, slot, reply & PA);
        if owner == ROOT {
            self.handles.push((reply >> 48, alloc::vec![slot]));
        }
        Ok(slot)
    }

    fn alloc_copy(&mut self, owner: Owner) -> Result<Slot, Error> {
        let slot = self.slot()?;
        self.keep(owner, slot, 0);
        Ok(slot)
    }

    /// Only the copy goes: the object is `init`'s to free, with its owner. A slot already
    /// freed (a piece's frame, freed with the piece) is left alone.
    fn free(&mut self, slot: Slot) -> Result<(), Error> {
        let mut found = false;
        for list in self.owned.iter_mut() {
            let before = list.len();
            list.retain(|&s| s != slot);
            found |= list.len() != before;
        }
        if !found {
            return Ok(());
        }
        let _ = abs(slot).delete();
        self.paddrs.retain(|p| p.0 != slot);
        self.free.push(slot);
        Ok(())
    }
}

/// Takes the lowest run of `n` consecutive slots out of `free`; returns its first slot.
fn take_run(free: &mut Vec<Slot>, n: usize) -> Option<usize> {
    free.sort_unstable();
    let mut start = 0;
    for i in 0..free.len() {
        if i > 0 && free[i] != free[i - 1] + 1 {
            start = i;
        }
        if i + 1 - start == n {
            let first = free[start] as usize;
            free.drain(start..=i);
            return Some(first);
        }
    }
    None
}

/// Deletes a cap `sysinit` holds and frees its slot.
pub fn delete(slot: Slot) -> Result<(), Error> {
    with(|r| r.free(slot))
}
