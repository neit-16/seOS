//! `nic` (ADR-35): the driver of one network card, a process of its own; `init`
//! starts one per card: virtio-net (PCI or MMIO), or Intel 82574L or 82576. Frames go to and from `net` through the card's shared region
//! (`abi::NicPage` and two rings); `net` keeps TCP/IP, the firewall, capture and loopback. If
//! `nic` crashes, `init` starts it again and TCP sends again what was lost.
#![no_std]
#![no_main]

extern crate alloc;

mod card;

use alloc::string::String;
use core::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed, Release};

use abi::nic::{REGION, RX, SLOT, SLOTS, TX};
use card::Card;
use libos::eprintln;
use libos::sel4::{seL4_IPCBuffer, seL4_Word};
use server::{Ctx, Handler, Op, Reply, Request, Response, Status};
use virtio_net::Bus;
use virtio_net::virtio_drivers::transport::mmio::{MmioTransport, VirtIOHeader};
use virtio_net::virtio_drivers::transport::pci::PciTransport;
use virtio_net::virtio_drivers::transport::pci::bus::{DeviceFunction, PciRoot};
use virtio_net::virtio_drivers::transport::{InterruptStatus, Transport as _};

libos::entry!(main);

fn ipc() -> &'static mut seL4_IPCBuffer {
    // SAFETY: init maps the IPC buffer there; nic is single-threaded.
    unsafe { &mut *(abi::IPC_BUFFER as *mut seL4_IPCBuffer) }
}

fn page() -> &'static abi::NicPage {
    // SAFETY: init maps the card's shared region at REGION before starting nic; its first page
    // is a NicPage of atomics.
    unsafe { &*(REGION as *const abi::NicPage) }
}

/// Ring slot `i` of the region at offset `off` (RX or TX).
fn slot(off: usize, i: u32) -> &'static mut [u8] {
    // SAFETY: the region is mapped (SIZE bytes); a slot is written by one side at a time: the
    // ring's producer until it moves its head past it, then the consumer until its tail does.
    unsafe {
        core::slice::from_raw_parts_mut(
            (REGION + off + (i % SLOTS) as usize * SLOT) as *mut u8,
            SLOT,
        )
    }
}

fn signal_net() {
    ipc().seL4_Signal(abi::nic::CAP_NET as seL4_Word);
}

/// ADR-51: the Intel card through `dmaguard`. A refusal means this driver asked for
/// what it must not (`init` is ending it): stop here.
fn guard(code: u64, offset: u64, len: u64) -> u64 {
    libos::Handle::from_slot(abi::dmaguard::CAP_GUARD)
        .call(Op::Control, code, offset, len)
        .expect("dmaguard refused a request")
}

struct Guarded;

impl e1000::Guard for Guarded {
    fn write(&self, reg: usize, value: u32) {
        guard(abi::dmaguard::REG | 4 << 8, reg as u64, value as u64);
    }

    fn object(&self, kind: u8, bytes: usize, shadow: usize) -> usize {
        let len = bytes as u64 | (shadow as u64 + 1) << 32;
        guard(abi::dmaguard::OBJECT, kind as u64, len) as usize
    }

    fn sync(&self, ring: usize, tail: u32) {
        guard(abi::dmaguard::SYNC, ring as u64, tail as u64);
    }

    fn control(&self) -> (usize, u64) {
        let pa = guard(abi::dmaguard::CONTROL_PA, 0, 0);
        (abi::dmaguard::CONTROL, pa)
    }

    fn clean(&self, va: usize, len: usize) {
        libos::dma::to_device(va, len);
    }

    fn clean_invalidate(&self, va: usize, len: usize) {
        libos::dma::from_device(va, len);
    }
}

// One per process, for its whole life: the size difference costs nothing.
#[allow(clippy::large_enum_variant)]
enum Dev {
    /// With its device configuration (MAC, then the link status at +6), if it has one.
    Virtio(Card, usize),
    Intel(e1000::E1000<Guarded>),
}

struct Nic {
    card: Dev,
}

impl Nic {
    /// The link: virtio-net's `STATUS` bit 0 (up without one), the Intel card's `STATUS.LU`.
    fn link_up(&self) -> bool {
        match &self.card {
            Dev::Virtio(_, 0) => true,
            Dev::Virtio(_, cfg) => {
                // SAFETY: the device configuration is mapped there (device memory); offset 6 is
                // the 16-bit status register.
                let status = unsafe { core::ptr::read_volatile((cfg + 6) as *const u16) };
                status & 1 != 0
            }
            Dev::Intel(c) => c.link_up(),
        }
    }

    /// Frames from the card into the receive ring, frames from the send ring to the card.
    fn service(&mut self) {
        let p = page();
        let mut wake = false;
        let mut deliver = |packet: &[u8]| {
            let head = p.rx_head.load(Relaxed);
            // No room: net is behind, the frame is dropped (as a full card queue would).
            if head.wrapping_sub(p.rx_tail.load(Acquire)) < SLOTS {
                let n = packet.len().min(SLOT);
                slot(RX, head)[..n].copy_from_slice(&packet[..n]);
                p.rx_len[(head % SLOTS) as usize].store(n as u16, Relaxed);
                p.rx_head.store(head.wrapping_add(1), Release);
                wake = true;
            }
        };
        match &mut self.card {
            Dev::Virtio(card, _) => {
                while let Ok(frame) = card.receive() {
                    deliver(frame.packet());
                    let _ = card.recycle_rx_buffer(frame);
                }
            }
            Dev::Intel(c) => c.receive(deliver),
        }
        let mut took = false;
        loop {
            let tail = p.tx_tail.load(Relaxed);
            if tail == p.tx_head.load(Acquire) {
                break;
            }
            // net's length is not trusted: past a bounce slot, the driver would panic.
            let len = p.tx_len[(tail % SLOTS) as usize].load(Relaxed) as usize;
            match &mut self.card {
                Dev::Virtio(card, _) => {
                    if !card.can_send() {
                        break;
                    }
                    let n = len.min(card::MAX_FRAME);
                    let mut frame = card.new_tx_buffer(n);
                    frame.packet_mut().copy_from_slice(&slot(TX, tail)[..n]);
                    let _ = card.send(frame);
                }
                Dev::Intel(c) => {
                    if !c.can_send() {
                        break;
                    }
                    c.send(&slot(TX, tail)[..len.min(SLOT)]);
                }
            }
            p.tx_tail.store(tail.wrapping_add(1), Release);
            took = true;
        }
        if took && p.tx_full.swap(0, AcqRel) != 0 {
            wake = true;
        }
        // ADR-51: the device sees new entries only once dmaguard copies them.
        match &mut self.card {
            Dev::Virtio(..) => virtio_net::sync(),
            Dev::Intel(c) => c.flush(),
        }
        if wake {
            signal_net();
        }
    }
}

impl Handler for Nic {
    /// nic has no clients.
    fn request(&mut self, _ctx: &mut Ctx, _badge: u64, _req: Request) -> Reply {
        Reply::Now(Response::err(Status::BadRequest))
    }

    fn notified(&mut self, _ctx: &mut Ctx, bits: u64) {
        // Test builds: the "bad driver"; dmaguard refuses, init ends nic.
        if bits & abi::nic::NOTIFY_ATTACK != 0 {
            let pa = page().attack.load(Acquire);
            match &mut self.card {
                Dev::Virtio(..) => virtio_net::attack(1, pa),
                Dev::Intel(c) => c.attack(pa),
            }
        }
        if bits & abi::NOTIFY_IRQ != 0 {
            // Clear the card's interrupt before acknowledging the line (it may be shared).
            let link = match &mut self.card {
                Dev::Virtio(card, _) => card
                    .ack_interrupt()
                    .contains(InterruptStatus::DEVICE_CONFIGURATION_INTERRUPT),
                Dev::Intel(c) => c.ack_interrupt() & e1000::ICR_LSC != 0,
            };
            ipc().seL4_IRQHandler_Ack(abi::CAP_IRQ as seL4_Word);
            if link {
                page().link.store(self.link_up() as u32, Release);
                signal_net();
            }
        }
        self.service();
    }
}

/// Sets up the PCI card at `bdf`, by its vendor.
fn start_pci(bdf: u16) -> Result<Dev, String> {
    let mut list = [abi::PciInfo::default(); 32];
    let n = libos::sys::pci_devices(&mut list).unwrap_or(0);
    let dev = list[..n]
        .iter()
        .find(|d| d.bdf == bdf)
        .ok_or_else(|| alloc::format!("no PCI function {bdf:#x}"))?;
    if dev.vendor == abi::nic::INTEL {
        return start_intel(dev);
    }
    let (card, cfg) = start_card(dev)?;
    Ok(Dev::Virtio(card, cfg))
}

/// The Intel card: its registers (BAR 0), DMA region, interrupt line, then its queues.
fn start_intel(dev: &abi::PciInfo) -> Result<Dev, String> {
    let regs = libos::sys::map_pci(dev.bdf, 0).map_err(|e| alloc::format!("BAR 0: {e:?}"))?;
    let dma_pa = libos::sys::dma_alloc(e1000::AREA).map_err(|e| alloc::format!("DMA: {e:?}"))?;
    let model = if dev.device == abi::nic::IGB {
        e1000::Model::Igb
    } else {
        e1000::Model::E1000e
    };
    let card = e1000::E1000::new(Guarded, model, regs, abi::DMA, dma_pa)
        .map_err(|e| alloc::format!("Intel {:04x}: {e}", dev.device))?;
    // The 82576's reset takes its link down until autonegotiation ends (500 ms on QEMU, a few
    // seconds on hardware): a driver restart must not look to `net` like a pulled cable (it
    // would start DHCP again and drop connections). A link still down after 3 s is reported so.
    for _ in 0..30 {
        if card.link_up() {
            break;
        }
        let _ = libos::sleep(core::time::Duration::from_millis(100));
    }
    // The line only now: a shared one (the disk's, ADR-24) waits for every holder to answer, so
    // it must not be held during the wait. The card cannot interrupt yet (all masked since its
    // reset, until `enable_interrupts`).
    libos::sys::pci_irq(dev.irq).map_err(|e| alloc::format!("IRQ: {e:?}"))?;
    Ok(Dev::Intel(card))
}

/// Sets up the virtio card `dev`: its registers, DMA memory, interrupt line and queues; returns
/// the card and where its device configuration is (0 if it has no link status).
fn start_card(dev: &abi::PciInfo) -> Result<(Card, usize), String> {
    let config = libos::sys::map_pci(dev.bdf, abi::init::PCI_CONFIG_BAR)
        .map_err(|e| alloc::format!("configuration page: {e:?}"))?;
    let mut bar_va = [0usize; 6];
    for (bar, slot) in bar_va.iter_mut().enumerate() {
        if dev.bar_len[bar] != 0
            && let Ok(va) = libos::sys::map_pci(dev.bdf, bar as u8)
        {
            virtio_net::add_bar(bar as u8, dev.bar[bar], va);
            *slot = va;
        }
    }
    let dma_pa =
        libos::sys::dma_alloc(virtio_net::DRIVER_AREA).map_err(|e| alloc::format!("DMA: {e:?}"))?;
    virtio_net::init_dma(abi::DMA, dma_pa, virtio_net::DRIVER_AREA);
    let mut root = PciRoot::new(virtio_net::Config::new(config, dev.bar_len));
    let function = DeviceFunction {
        bus: 0,
        device: (dev.bdf >> 3) as u8,
        function: (dev.bdf & 7) as u8,
    };
    let (bar, offset) = virtio_net::common_cfg(&virtio_net::Config::new(config, dev.bar_len))
        .ok_or_else(|| String::from("virtio: no common configuration"))?;
    let common = bar_va
        .get(bar as usize)
        .filter(|&&va| va != 0)
        .ok_or_else(|| String::from("virtio: common configuration in an unmapped BAR"))?
        + offset as usize;
    let device_cfg = virtio_net::device_cfg(&virtio_net::Config::new(config, dev.bar_len))
        .and_then(|(bar, off)| {
            Some(*bar_va.get(bar as usize).filter(|&&va| va != 0)? + off as usize)
        })
        .unwrap_or(0);
    let mut bus = Bus::Pci(virtio_net::Transport {
        inner: core::mem::ManuallyDrop::new(
            PciTransport::new::<virtio_net::Hal, _>(&mut root, function)
                .map_err(|e| alloc::format!("virtio: {e:?}"))?,
        ),
        common,
    });
    // The status means something only if the card offers VIRTIO_NET_F_STATUS (bit 16):
    // VirtualBox's does not (its field reads 0), so without it the link is always up.
    let has_status = bus.read_device_features() & (1 << 16) != 0;
    let device_cfg = if has_status { device_cfg } else { 0 };
    // The line first, then the card's queues: once the card can interrupt, its driver must be
    // there to answer (the line may be shared with the disk, ADR-24).
    libos::sys::pci_irq(dev.irq).map_err(|e| alloc::format!("IRQ: {e:?}"))?;
    let card = Card::new(bus, card::BUF_LEN).map_err(|e| alloc::format!("{e:?}"))?;
    Ok((card, device_cfg))
}

/// Sets up the virtio-mmio card whose registers are at physical address `pa`: init mapped
/// their page at `abi::nic::MMIO` and gave its interrupt in `CAP_IRQ` (a line of its own).
fn start_mmio(pa: u64) -> Result<(Card, usize), String> {
    let dma_pa =
        libos::sys::dma_alloc(virtio_net::DRIVER_AREA).map_err(|e| alloc::format!("DMA: {e:?}"))?;
    virtio_net::init_dma(abi::DMA, dma_pa, virtio_net::DRIVER_AREA);
    let va = abi::nic::MMIO + (pa as usize & (abi::PAGE - 1));
    let header = core::ptr::NonNull::new(va as *mut VirtIOHeader).ok_or("no MMIO address")?;
    // SAFETY: init mapped the transport's page (device memory) for nic's whole life; the
    // transport and its configuration are MMIO_SIZE bytes from `va`, inside that page.
    let transport = unsafe { MmioTransport::new(header, abi::nic::MMIO_SIZE) }
        .map_err(|e| alloc::format!("virtio-mmio: {e:?}"))?;
    // ADR-51: its writes go through dmaguard, its page as BAR slot BAR_MMIO.
    virtio_net::add_bar(
        abi::dmaguard::BAR_MMIO as u8,
        pa & !(abi::PAGE as u64 - 1),
        abi::nic::MMIO,
    );
    let mut bus = Bus::Mmio(core::mem::ManuallyDrop::new(transport), va);
    let has_status = bus.read_device_features() & (1 << 16) != 0;
    // The device configuration follows the registers at 0x100 (MAC, then the status at +6).
    let device_cfg = if has_status { va + 0x100 } else { 0 };
    let card = Card::new(bus, card::BUF_LEN).map_err(|e| alloc::format!("{e:?}"))?;
    Ok((card, device_cfg))
}

fn main(args: libos::Args) -> i64 {
    libos::dma::configure(&args);
    let hex = |key: &str| {
        args.iter()
            .find_map(|a| a.strip_prefix(key))
            .and_then(|v| u64::from_str_radix(v, 16).ok())
    };
    let started = match (hex("pci="), hex("mmio=")) {
        (Some(bdf), _) => start_pci(bdf as u16),
        (None, Some(pa)) => start_mmio(pa).map(|(card, cfg)| Dev::Virtio(card, cfg)),
        (None, None) => Err(String::from("no card given")),
    };
    let mut card = match started {
        Ok(c) => c,
        Err(e) => {
            eprintln!("nic: {e}");
            // 1 (not a crash): init leaves the restart to svcmgr's backoff.
            return 1;
        }
    };
    let mac = match &mut card {
        Dev::Virtio(c, _) => {
            c.enable_interrupts();
            c.mac_address()
        }
        Dev::Intel(c) => {
            c.enable_interrupts();
            c.mac_address()
        }
    };
    let mut nic = Nic { card };
    let p = page();
    let mac48 = mac.iter().fold(0u64, |m, &b| m << 8 | b as u64);
    p.mac.store(mac48, Relaxed);
    p.link.store(nic.link_up() as u32, Relaxed);
    // Ready: net may now use the card (a restart bumps it again).
    p.generation.fetch_add(1, Release);
    signal_net();
    // Frames that came while nic was starting (a restart).
    nic.service();
    server::run(&mut nic)
}
