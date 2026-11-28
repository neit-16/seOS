//! Mapping frames into a VSpace, creating missing paging structures on the way.

use resource::{Allocator, Error, Owner, Slot};
#[cfg(feature = "selftest")]
use sel4::FrameObjectType;
use sel4::{CapRights, TranslationTableObjectType, VmAttributes};

use crate::kernel::{Sel4, cap, err};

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

#[cfg(feature = "selftest")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageSize {
    Small,
    Large,
}

#[cfg(feature = "selftest")]
impl PageSize {
    pub const fn frame(self) -> FrameObjectType {
        match self {
            PageSize::Small => FrameObjectType::SmallPage,
            PageSize::Large => FrameObjectType::LargePage,
        }
    }

    pub const fn bytes(self) -> usize {
        self.frame().bytes()
    }
}

/// Maps `frame` at `vaddr` in `vspace`; page tables it needs are allocated to `owner`.
pub fn map(
    r: &mut Allocator<Sel4>,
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
            Err(sel4::Error::FailedLookup) => {
                let slot = r.alloc(owner, TranslationTableObjectType::PT.blueprint())?;
                cap::<sel4::cap_type::PT>(slot)
                    .pt_map(vspace, vaddr, VmAttributes::DEFAULT)
                    .map_err(|e| {
                        let _ = r.free(slot);
                        err(e)
                    })?;
            }
            Err(e) => return Err(err(e)),
        }
    }
}

/// Allocates and maps `len` bytes of zeroed RAM at `vaddr` (both page aligned) for `owner`.
#[cfg(feature = "selftest")]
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
        if let Err(e) = map(r, owner, vspace, frame, page, rights) {
            r.free(frame)?;
            return Err(e);
        }
    }
    Ok(())
}
