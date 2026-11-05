//! Mapping frames into a VSpace, creating missing paging structures on the way.

use resource::{Allocator, Error, Owner, Slot};
use sel4::{CapRights, FrameObjectType, TranslationTableObjectType as Table, VmAttributes};

use crate::kernel::{Sel4, cap, err};

/// There is no read-write-execute variant: W^X by construction.
/// Note: seL4 on x86_64 maps user pages without the NX bit, so `R` and `RW` pages are still
/// executable in hardware; this only stops us asking for writable code.
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)] // R and RX are for ELF segments
pub enum Rights {
    R,
    RW,
    RX,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageSize {
    Small,
    Large,
}

impl PageSize {
    pub const fn frame(self) -> FrameObjectType {
        match self {
            PageSize::Small => FrameObjectType::_4k,
            PageSize::Large => FrameObjectType::LargePage,
        }
    }

    pub const fn bytes(self) -> usize {
        self.frame().bytes()
    }
}

/// Maps `frame` at `vaddr` in `vspace`; paging structures it needs are allocated to `owner`.
pub fn map(
    r: &mut Allocator<Sel4>,
    owner: Owner,
    vspace: sel4::cap::VSpace,
    frame: Slot,
    size: PageSize,
    vaddr: usize,
    rights: Rights,
) -> Result<(), Error> {
    let cap_rights = match rights {
        Rights::R | Rights::RX => CapRights::read_only(),
        Rights::RW => CapRights::read_write(),
    };
    let frame = cap::<sel4::cap_type::UnspecifiedPage>(frame);
    loop {
        match frame.frame_map(vspace, vaddr, cap_rights.clone(), VmAttributes::DEFAULT) {
            Ok(()) => return Ok(()),
            Err(sel4::Error::FailedLookup) => add_table(r, owner, vspace, size, vaddr)?,
            Err(e) => return Err(err(e)),
        }
    }
}

/// Adds the lowest missing paging structure above `vaddr`.
fn add_table(
    r: &mut Allocator<Sel4>,
    owner: Owner,
    vspace: sel4::cap::VSpace,
    size: PageSize,
    vaddr: usize,
) -> Result<(), Error> {
    let levels: &[Table] = match size {
        PageSize::Small => &[Table::PageTable, Table::PageDirectory, Table::PDPT],
        PageSize::Large => &[Table::PageDirectory, Table::PDPT],
    };
    for &level in levels {
        let slot = r.alloc(owner, level.blueprint())?;
        let table = cap::<sel4::cap_type::UnspecifiedIntermediateTranslationTable>(slot);
        match table.generic_intermediate_translation_table_map(
            level,
            vspace,
            vaddr,
            VmAttributes::DEFAULT,
        ) {
            Ok(()) => return Ok(()),
            // The level above is missing too: drop this one and try one level up.
            Err(sel4::Error::FailedLookup) => r.free(slot)?,
            Err(e) => {
                r.free(slot)?;
                return Err(err(e));
            }
        }
    }
    Err(err(sel4::Error::FailedLookup))
}

/// Allocates and maps `len` bytes of zeroed RAM at `vaddr` (both page aligned) for `owner`.
pub fn map_ram(
    r: &mut Allocator<Sel4>,
    owner: Owner,
    vaddr: usize,
    len: usize,
    size: PageSize,
    rights: Rights,
) -> Result<(), Error> {
    let vspace = sel4::init_thread::slot::VSPACE.cap();
    for page in (vaddr..vaddr + len).step_by(size.bytes()) {
        let frame = r.alloc(owner, size.frame().blueprint())?;
        if let Err(e) = map(r, owner, vspace, frame, size, page, rights) {
            r.free(frame)?;
            return Err(e);
        }
    }
    Ok(())
}
