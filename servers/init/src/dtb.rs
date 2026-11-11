//! Device addresses and IRQs from the DTB the bootloader passed to seL4.

use fdt::Fdt;
use sel4::BootInfoExtraId;

/// The DTB seL4 copied into the bootinfo frames; it lives as long as init.
pub fn from_bootinfo(bootinfo: &sel4::BootInfoPtr) -> Fdt<'static> {
    let extra = bootinfo
        .extra()
        .find(|e| e.id == BootInfoExtraId::Fdt)
        .expect("bootinfo has no DTB");
    // SAFETY: bootinfo (and the DTB in it) stays mapped and unchanged for init's lifetime.
    let bytes =
        unsafe { core::slice::from_raw_parts(extra.content().as_ptr(), extra.content().len()) };
    Fdt::new(bytes).expect("malformed DTB")
}

pub struct Device {
    pub paddr: u64,
    /// GIC interrupt ID (SPIs start at 32), if the node has one.
    pub irq: Option<usize>,
}

/// First node with `compatible` string `compat`.
pub fn device(dtb: &Fdt, compat: &str) -> Option<Device> {
    let node = dtb.find_compatible(&[compat])?;
    let reg = node.reg()?.next()?;
    // GIC binding: <type number flags>; type 0 = SPI (ID number + 32), 1 = PPI (number + 16).
    let irq = node.property("interrupts").and_then(|p| {
        let cell = |i: usize| {
            Some(u32::from_be_bytes(
                p.value.get(i * 4..i * 4 + 4)?.try_into().ok()?,
            ))
        };
        let base = match cell(0)? {
            0 => 32,
            1 => 16,
            _ => return None,
        };
        Some(base + cell(1)? as usize)
    });
    Some(Device {
        paddr: reg.starting_address as u64,
        irq,
    })
}

/// Whether the first node with `compatible` string `compat` has property `prop`.
pub fn has_property(dtb: &Fdt, compat: &str, prop: &str) -> bool {
    dtb.find_compatible(&[compat])
        .is_some_and(|n| n.property(prop).is_some())
}

/// The GPIO pin of the power button (`gpio-keys`/`poweroff`, `gpios = <&pl061 pin flags>`).
pub fn power_button_pin(dtb: &Fdt) -> Option<u32> {
    let gpios = dtb
        .find_node("/gpio-keys/poweroff")?
        .property("gpios")?
        .value;
    Some(u32::from_be_bytes(gpios.get(4..8)?.try_into().ok()?))
}
