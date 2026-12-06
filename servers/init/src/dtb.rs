//! Device addresses and IRQs from the DTB the bootloader passed to seL4.

use fdt::Fdt;
use sel4::BootInfoExtraId;

/// The DTB seL4 copied into the bootinfo frames; it lives as long as init.
pub fn bytes(bootinfo: &sel4::BootInfoPtr) -> &'static [u8] {
    let extra = bootinfo
        .extra()
        .find(|e| e.id == BootInfoExtraId::Fdt)
        .expect("bootinfo has no DTB");
    // SAFETY: bootinfo (and the DTB in it) stays mapped and unchanged for init's lifetime.
    unsafe { core::slice::from_raw_parts(extra.content().as_ptr(), extra.content().len()) }
}

pub fn from_bootinfo(bootinfo: &sel4::BootInfoPtr) -> Fdt<'static> {
    Fdt::new(bytes(bootinfo)).expect("malformed DTB")
}

#[cfg(feature = "selftest")]
pub use devtree::Device;
pub use devtree::{device, no_uart, set_no_uart};
