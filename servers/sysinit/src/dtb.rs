//! The DTB `init` copies for `sysinit` (ADR-54); what is read from it is `devtree`'s.

pub use devtree::*;

/// The DTB `init` copied at `abi::sysinit::DTB_AT` (`len` bytes, the `dtb=` argument).
pub fn copied(len: usize) -> Option<Fdt<'static>> {
    // SAFETY: init maps the copy there, read-only, for sysinit's life.
    let bytes = unsafe { core::slice::from_raw_parts(abi::sysinit::DTB_AT as *const u8, len) };
    Fdt::new(bytes).ok()
}
