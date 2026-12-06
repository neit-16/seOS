//! Kernel objects through one CNode (ADR-54): `resource::Kernel` over the CNode of
//! the thread using it, and mapping frames into a VSpace. The root task (`init`) uses its root
//! CNode; `sysinit` the CNode `init` gives it, shaped the same way (a slot's CPtr is its index,
//! resolved to 64 bits).
#![no_std]

extern crate alloc;

use core::sync::atomic::{AtomicUsize, Ordering};

use resource::{Allocator, Error, KINDS, Kernel, Owner, Slot};
use sel4::init_thread;
use sel4::{CapRights, TranslationTableObjectType, VmAttributes};

/// The slot of this thread's own CNode cap: the root task's initial one by default.
static CNODE: AtomicUsize = AtomicUsize::new(2); // seL4_CapInitThreadCNode

/// A thread whose CNode cap is not at the root task's slot names it once, first.
pub fn set_cnode(slot: Slot) {
    CNODE.store(slot as usize, Ordering::Relaxed);
}

fn cnode() -> sel4::cap::CNode {
    cap(CNODE.load(Ordering::Relaxed) as Slot)
}

pub struct Sel4;

pub fn code(e: sel4::Error) -> u32 {
    e.into_sys()
}

pub fn err(e: sel4::Error) -> Error {
    Error::Kernel(code(e))
}

/// Absolute path of a slot in the root CNode.
pub fn abs(slot: Slot) -> sel4::AbsoluteCPtr {
    cnode().absolute_cptr(cptr(slot))
}

pub fn cptr(slot: Slot) -> sel4::CPtr {
    init_thread::Slot::<sel4::cap_type::Null>::from_index(slot as usize).cptr()
}

pub fn cap<T: sel4::CapType>(slot: Slot) -> sel4::Cap<T> {
    init_thread::Slot::<T>::from_index(slot as usize).cap()
}

impl Kernel for Sel4 {
    type Object = sel4::ObjectBlueprint;

    fn size_bits(obj: Self::Object) -> usize {
        obj.physical_size_bits()
    }

    fn kind(obj: Self::Object) -> usize {
        (obj.ty().into_sys() as usize).min(KINDS - 1)
    }

    fn untyped(size_bits: usize) -> Self::Object {
        sel4::ObjectBlueprint::Untyped { size_bits }
    }

    fn retype(&mut self, untyped: Slot, obj: Self::Object, dest: Slot) -> Result<(), u32> {
        let ut = cap::<sel4::cap_type::Untyped>(untyped);
        ut.untyped_retype(&obj, &cnode().absolute_cptr_for_self(), dest as usize, 1)
            .map_err(code)
    }

    fn revoke(&mut self, slot: Slot) -> Result<(), u32> {
        abs(slot).revoke().map_err(code)
    }

    fn delete(&mut self, slot: Slot) -> Result<(), u32> {
        abs(slot).delete().map_err(code)
    }
}

/// There is no read-write-execute variant: W^X by construction. Pages without X are mapped
/// `ExecuteNever`, so the CPU enforces it too.
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)] // R and RX are for ELF segments
pub enum Rights {
    R,
    RW,
    RX,
    /// Device registers (MMIO): read-write, uncached, never executable.
    Device,
    /// ADR-51: device registers a driver reads; its writes go through `dmaguard`.
    DeviceRO,
}

/// What the mapping helpers allocate through: the root task's allocator, or `sysinit`'s, which
/// asks `init` (ADR-54).
pub trait Alloc {
    fn alloc(&mut self, owner: Owner, obj: sel4::ObjectBlueprint) -> Result<Slot, Error>;
    /// An empty slot for a cap copy, freed with `owner`.
    fn alloc_copy(&mut self, owner: Owner) -> Result<Slot, Error>;
    fn free(&mut self, slot: Slot) -> Result<(), Error>;
    /// A page table for `owner`'s `vspace`, mapped where `vaddr` needs one (`sysinit` cannot
    /// do it itself: seL4 copies no unmapped page table cap).
    fn table(&mut self, owner: Owner, vspace: sel4::cap::VSpace, vaddr: usize)
    -> Result<(), Error>;
}

impl Alloc for Allocator<'_, Sel4> {
    fn table(
        &mut self,
        owner: Owner,
        vspace: sel4::cap::VSpace,
        vaddr: usize,
    ) -> Result<(), Error> {
        let slot = Allocator::alloc(self, owner, TranslationTableObjectType::PT.blueprint())?;
        cap::<sel4::cap_type::PT>(slot)
            .pt_map(vspace, vaddr, VmAttributes::DEFAULT)
            .map_err(|e| {
                let _ = Allocator::free(self, slot);
                err(e)
            })
    }

    fn alloc(&mut self, owner: Owner, obj: sel4::ObjectBlueprint) -> Result<Slot, Error> {
        Allocator::alloc(self, owner, obj)
    }

    fn alloc_copy(&mut self, owner: Owner) -> Result<Slot, Error> {
        Allocator::alloc_copy(self, owner)
    }

    fn free(&mut self, slot: Slot) -> Result<(), Error> {
        Allocator::free(self, slot)
    }
}

/// Maps `frame` at `vaddr` in `vspace`; page tables it needs are allocated to `owner`.
pub fn map(
    r: &mut impl Alloc,
    owner: Owner,
    vspace: sel4::cap::VSpace,
    frame: Slot,
    vaddr: usize,
    rights: Rights,
) -> Result<(), Error> {
    let xn = VmAttributes::EXECUTE_NEVER;
    let (cap_rights, attrs) = match rights {
        Rights::R => (CapRights::read_only(), VmAttributes::DEFAULT | xn),
        Rights::RW => (CapRights::read_write(), VmAttributes::DEFAULT | xn),
        Rights::RX => (CapRights::read_only(), VmAttributes::DEFAULT),
        Rights::Device => (CapRights::read_write(), VmAttributes::NONE | xn),
        Rights::DeviceRO => (CapRights::read_only(), VmAttributes::NONE | xn),
    };
    let frame = cap::<sel4::cap_type::UnspecifiedPage>(frame);
    loop {
        match frame.frame_map(vspace, vaddr, cap_rights.clone(), attrs) {
            Ok(()) => return Ok(()),
            // The kernel maps a new table at the highest missing level, so retry until all exist.
            Err(sel4::Error::FailedLookup) => r.table(owner, vspace, vaddr)?,
            Err(e) => return Err(err(e)),
        }
    }
}

/// A send-only copy of notification `ntfn` at `dst`, badged `abi`'s `NOTIFY_BADGE | bits`.
pub fn send_only(dst: sel4::AbsoluteCPtr, ntfn: Slot, badge: u64) -> Result<(), Error> {
    dst.mint(&abs(ntfn), CapRights::write_only(), badge)
        .map_err(err)
}

/// Allocates a frame for `owner` and maps it.
pub fn map_new(
    r: &mut impl Alloc,
    owner: Owner,
    vspace: sel4::cap::VSpace,
    vaddr: usize,
    rights: Rights,
    large: bool,
) -> Result<Slot, Error> {
    let kind = if large {
        sel4::FrameObjectType::LargePage
    } else {
        sel4::FrameObjectType::GRANULE
    };
    let frame = r.alloc(owner, kind.blueprint())?;
    map(r, owner, vspace, frame, vaddr, rights).inspect_err(|_| {
        let _ = r.free(frame);
    })?;
    Ok(frame)
}

/// Maps a copy of `frame` (owned by someone else) into `vspace` at `vaddr`; the copy belongs to
/// `owner`. Returns the copy.
pub fn map_copy(
    r: &mut impl Alloc,
    owner: Owner,
    vspace: sel4::cap::VSpace,
    frame: Slot,
    vaddr: usize,
    rights: Rights,
) -> Result<Slot, Error> {
    let copy = r.alloc_copy(owner)?;
    abs(copy).copy(&abs(frame), CapRights::all()).map_err(err)?;
    map(r, owner, vspace, copy, vaddr, rights)?;
    Ok(copy)
}

/// Maps copies of `frames` into `vspace` from `at` on, read-write (`map_copy`).
pub fn map_copies(
    r: &mut impl Alloc,
    owner: Owner,
    vspace: sel4::cap::VSpace,
    frames: &[Slot],
    at: usize,
) -> Result<(), Error> {
    for (k, &frame) in frames.iter().enumerate() {
        map_copy(r, owner, vspace, frame, at + k * 4096, Rights::RW)?;
    }
    Ok(())
}

/// A shared region of `size` bytes: fresh frames owned by the client, mapped at `client_at` in the
/// client and at `server_at` in the server. Cap copies for the server side belong to the client
/// too, so everything goes when the client ends. Returns the client's frames.
#[allow(clippy::too_many_arguments)]
pub fn share(
    r: &mut impl Alloc,
    client: Owner,
    client_vspace: sel4::cap::VSpace,
    client_at: usize,
    server: Owner,
    server_vspace: sel4::cap::VSpace,
    server_at: usize,
    size: usize,
) -> Result<alloc::vec::Vec<Slot>, Error> {
    let mut frames = alloc::vec::Vec::new();
    for off in (0..size).step_by(4096) {
        let frame = map_new(r, client, client_vspace, client_at + off, Rights::RW, false)?;
        frames.push(frame);
        let copy = r.alloc_copy(client)?;
        abs(copy).copy(&abs(frame), CapRights::all()).map_err(err)?;
        map(r, server, server_vspace, copy, server_at + off, Rights::RW)?;
    }
    Ok(frames)
}
