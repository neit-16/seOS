//! The hardware the servers drive, as `init` read it from the device tree and passed it in
//! `sysinit`'s arguments (`key=hex:hex...`).

#[derive(Clone, Default)]
pub struct Hw {
    /// The PL011's interrupt (`ui`); `None`: no serial port.
    pub uart_spi: Option<usize>,
    pub uart_quirk: bool,
    pub rtc: u64,
    pub rtc_spi: Option<usize>,
    /// The PL061's address and interrupt, when it has a power button, and the button's pin.
    pub gpio: Option<(u64, usize)>,
    pub power: Option<u32>,
    pub pcie: Option<crate::dtb::Pcie>,
    /// `fw_cfg`'s registers, for `ui`'s `ramfb`.
    pub fw_cfg: Option<u64>,
    /// virtio-mmio cards: registers and interrupt.
    pub mmio_nics: alloc::vec::Vec<(u64, usize)>,
    /// `init`'s build: no screen or USB (`headless`), self-tests (`selftest`).
    pub headless: bool,
    pub selftest: bool,
    /// The PCIe host bridge's devices snoop the CPU's caches (`dma-coherent`, as on QEMU and
    /// VirtualBox) and `init` did not ask for the operations anyway (`dma-ops`, the test
    /// suites' build): drivers skip the cache operations around DMA (ADR-58).
    pub dma_skip: bool,
    /// ADR-59: an SMMUv3's registers (QEMU's `iommu=smmuv3`), for `dmaguard`.
    pub smmu: Option<u64>,
}

impl Hw {
    /// From `init`'s arguments (`dtb=<length>`, `no-uart`, `headless`, `selftest`, `dma-ops`) and the
    /// device tree it copied.
    pub fn from_args(args: &libos::Args) -> Hw {
        let mut hw = Hw::default();
        let (mut len, mut dma_ops) = (0, false);
        for a in args.iter() {
            match a {
                "no-uart" => crate::dtb::set_no_uart(),
                "headless" => hw.headless = true,
                "selftest" => hw.selftest = true,
                "dma-ops" => dma_ops = true,
                _ => {
                    if let Some(v) = a.strip_prefix("dtb=") {
                        len = usize::from_str_radix(v, 16).unwrap_or(0);
                    }
                }
            }
        }
        let Some(dtb) = crate::dtb::copied(len.min(abi::sysinit::DTB_MAX)) else {
            return hw;
        };
        use crate::dtb::{all, device, has_property, pcie, power_button_pin};
        hw.uart_spi = device(&dtb, "arm,pl011").and_then(|d| d.irq);
        hw.uart_quirk = has_property(&dtb, "arm,pl011", "os,imsc-inverted");
        if let Some(rtc) = device(&dtb, "arm,pl031") {
            (hw.rtc, hw.rtc_spi) = (rtc.paddr, rtc.irq);
        }
        if let Some(g) = device(&dtb, "arm,pl061")
            && let (Some(spi), Some(pin)) = (g.irq, power_button_pin(&dtb))
        {
            (hw.gpio, hw.power) = (Some((g.paddr, spi)), Some(pin));
        }
        hw.pcie = pcie(&dtb);
        hw.smmu = device(&dtb, "arm,smmu-v3").map(|d| d.paddr);
        hw.dma_skip = !dma_ops && has_property(&dtb, "pci-host-ecam-generic", "dma-coherent");
        hw.fw_cfg = device(&dtb, "qemu,fw-cfg-mmio").map(|d| d.paddr);
        hw.mmio_nics = all(&dtb, "virtio,mmio")
            .iter()
            .filter_map(|d| Some((d.paddr, d.irq?)))
            .collect();
        hw
    }
}
