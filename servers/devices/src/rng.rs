//! virtio-rng: when the machine has one (QEMU `-device virtio-rng-pci`), 64 bytes from
//! the host's generator go into the pool at start, on top of jitter, the RTC and the disk's seed.
//! VirtualBox ARM has none: the other sources stay as they were.

use abi::PciInfo;
use virtio_net::virtio_drivers::device::rng::VirtIORng;
use virtio_net::virtio_drivers::transport::pci::PciTransport;
use virtio_net::virtio_drivers::transport::pci::bus::{DeviceFunction, PciRoot};

/// DMA for the one small virtqueue and its bounce slots (`virtio_net::init_dma`).
const DMA_LEN: usize = 32 << 10;

/// Bytes from the virtio-rng among `devices`, if there is one; `Err` says why not.
pub fn read(devices: &[PciInfo]) -> Result<[u8; 64], &'static str> {
    let dev = devices
        .iter()
        .find(|d| d.vendor == 0x1af4 && matches!(d.device, 0x1005 | 0x1044))
        .ok_or("none")?;
    let config = libos::sys::map_pci(dev.bdf, abi::init::PCI_CONFIG_BAR).map_err(|_| "config")?;
    let mut bar_va = [0usize; 6];
    for (bar, slot) in bar_va.iter_mut().enumerate() {
        if dev.bar_len[bar] != 0
            && let Ok(va) = libos::sys::map_pci(dev.bdf, bar as u8)
        {
            virtio_net::add_bar(bar as u8, dev.bar[bar], va);
            *slot = va;
        }
    }
    let pa = libos::sys::dma_alloc(DMA_LEN).map_err(|_| "DMA")?;
    virtio_net::init_dma(abi::DMA, pa, DMA_LEN);
    let (bar, offset) = virtio_net::common_cfg(&virtio_net::Config::new(config, dev.bar_len))
        .ok_or("no common config")?;
    let common = bar_va
        .get(bar as usize)
        .filter(|&&va| va != 0)
        .ok_or("common config not mapped")?
        + offset as usize;
    let function = DeviceFunction {
        bus: 0,
        device: (dev.bdf >> 3) as u8,
        function: (dev.bdf & 7) as u8,
    };
    let mut root = PciRoot::new(virtio_net::Config::new(config, dev.bar_len));
    let transport = virtio_net::Transport {
        inner: core::mem::ManuallyDrop::new(
            PciTransport::new::<virtio_net::Hal, _>(&mut root, function)
                .map_err(|_| "transport")?,
        ),
        common,
    };
    let mut rng = VirtIORng::<virtio_net::Hal, _>::new(virtio_net::Bus::Pci(transport))
        .map_err(|_| "setup")?;
    let mut out = [0u8; 64];
    let mut got = 0;
    // A device may return fewer bytes than asked: ask again (a few times at most).
    for _ in 0..8 {
        if got == out.len() {
            break;
        }
        got += rng.request_entropy(&mut out[got..]).map_err(|_| "read")?;
    }
    if got < out.len() {
        return Err("short read");
    }
    Ok(out)
}
