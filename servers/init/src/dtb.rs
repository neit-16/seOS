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

pub struct Device {
    pub paddr: u64,
    /// GIC interrupt ID (SPIs start at 32), if the node has one (the self-tests' PL031).
    #[cfg_attr(not(feature = "selftest"), allow(dead_code))]
    pub irq: Option<usize>,
}

/// VirtualBox with its serial port off (the release OVA) has no PL011, and moves the
/// PL031 and PL061 up into the places (address and interrupt) of the PL011 and the PL031. The
/// DTB built into the kernel describes the machine with the serial port (ADR-16);
/// `console::init` finds out which one this is.
static NO_UART: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

pub fn set_no_uart() {
    NO_UART.store(true, core::sync::atomic::Ordering::Relaxed);
}

pub fn no_uart() -> bool {
    NO_UART.load(core::sync::atomic::Ordering::Relaxed)
}

/// First node with `compatible` string `compat`, as this machine has it.
pub fn device(dtb: &Fdt, compat: &str) -> Option<Device> {
    if NO_UART.load(core::sync::atomic::Ordering::Relaxed) {
        match compat {
            "arm,pl011" => return None,
            "arm,pl031" => return node(dtb, "arm,pl011"),
            "arm,pl061" => return node(dtb, "arm,pl031"),
            _ => {}
        }
    }
    node(dtb, compat)
}

/// First node with `compatible` string `compat`, as the DTB says.
fn node(dtb: &Fdt, compat: &str) -> Option<Device> {
    device_of(&dtb.find_compatible(&[compat])?)
}

fn device_of(node: &fdt::node::FdtNode) -> Option<Device> {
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
