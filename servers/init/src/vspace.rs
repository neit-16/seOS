//! Mapping frames into a VSpace, creating missing paging structures on the way.

pub use caps::{Rights, map};
#[cfg(feature = "selftest")]
use {
    crate::kernel::Sel4,
    resource::{Allocator, Error, Owner},
    sel4::FrameObjectType,
};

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
