//! Device addresses and IRQs from the DTB the bootloader passed to seL4.

use alloc::vec::Vec;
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

/// VirtualBox with its serial port off (the release OVA) has no PL011, and moves the
/// PL031 and PL061 up into the places (address and interrupt) of the PL011 and the PL031. The
/// DTB built into the kernel describes the machine with the serial port (ADR-16);
/// `console::init` finds out which one this is.
static NO_UART: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

pub fn set_no_uart() {
    NO_UART.store(true, core::sync::atomic::Ordering::Relaxed);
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

/// Every node with `compatible` string `compat` (QEMU `virt`'s 32 virtio-mmio transports).
pub fn all(dtb: &Fdt, compat: &str) -> Vec<Device> {
    dtb.all_nodes()
        .filter(|n| n.compatible().is_some_and(|c| c.all().any(|s| s == compat)))
        .filter_map(|n| device_of(&n))
        .collect()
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

/// Whether the first node with `compatible` string `compat` has property `prop`.
pub fn has_property(dtb: &Fdt, compat: &str, prop: &str) -> bool {
    dtb.find_compatible(&[compat])
        .is_some_and(|n| n.property(prop).is_some())
}

#[derive(Clone)]
pub struct Pcie {
    pub ecam: u64,
    /// The 32-bit MMIO window for device BARs.
    pub mmio: u64,
    pub mmio_len: u64,
    /// GIC interrupt ID of INTA on device 0; `devices` applies the standard swizzle.
    pub irq: usize,
}

/// The PCIe host bridge (`pci-host-ecam-generic`), if the DTB has one.
pub fn pcie(dtb: &Fdt) -> Option<Pcie> {
    let node = dtb.find_compatible(&["pci-host-ecam-generic"])?;
    let ecam = node.reg()?.next()?.starting_address as u64;
    let cells = |name: &str| -> Option<Vec<u32>> {
        let v = node.property(name)?.value;
        Some(
            v.as_chunks::<4>()
                .0
                .iter()
                .map(|c| u32::from_be_bytes(*c))
                .collect(),
        )
    };
    // ranges: <flags addr_hi addr_lo  parent_hi parent_lo  size_hi size_lo>; flags 0x02000000
    // is 32-bit memory.
    let ranges = cells("ranges")?;
    let r = ranges
        .as_chunks::<7>()
        .0
        .iter()
        .find(|r| r[0] & 0x0300_0000 == 0x0200_0000)?;
    let (mmio, mmio_len) = (
        (r[3] as u64) << 32 | r[4] as u64,
        (r[5] as u64) << 32 | r[6] as u64,
    );
    // interrupt-map: <child(3) pin phandle  gic-addr(2) type number flags>, 10 cells an entry;
    // entry 0 is device 0, INTA. shortcut: assumes the GIC has 2 address cells (true on both
    // targets); read #address-cells of the GIC if another DTB differs.
    let map = cells("interrupt-map")?;
    let mut irq = 32 + *map.get(8)? as usize;
    // Without its serial port, VirtualBox numbers the PCIe lines one lower too (`NO_UART`).
    if NO_UART.load(core::sync::atomic::Ordering::Relaxed) {
        irq -= 1;
    }
    Some(Pcie {
        ecam,
        mmio,
        mmio_len,
        irq,
    })
}

/// The GPIO pin of the power button (`gpio-keys`/`poweroff`, `gpios = <&pl061 pin flags>`).
pub fn power_button_pin(dtb: &Fdt) -> Option<u32> {
    let gpios = dtb
        .find_node("/gpio-keys/poweroff")?
        .property("gpios")?
        .value;
    Some(u32::from_be_bytes(gpios.get(4..8)?.try_into().ok()?))
}
