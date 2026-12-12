//! Starting each server: the part that is `sysinit`'s (ADR-54). `init` gives every server its
//! image, threads, scheduling context, bound notification, console and sessions, and the pages
//! it shares with `init`; here it gets its devices, its DMA regions, its `dmaguard` window and
//! the notifications it shares with the other servers.

use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use abi::{PAGE, sysinit as si};
use caps::{Alloc, Rights, abs, cap, map, map_copies, map_copy};
use resource::Slot;
use sel4::FrameObjectType;

use crate::guard::{guard_map, guard_mmio, guard_table};
use crate::res::{self, ROOT, Remote};
use crate::{Built, Kind, SpawnError, Sys, give_send, kernel, my_vspace, owner_of, say, send_only};

/// Where `sysinit` maps the pages it keeps.
pub const SYS_BLK_PAGE: usize = 0x62_0000_4000;
pub const SYS_HID_PAGE: usize = 0x62_0000_5000;
pub const SYS_DEV_PAGE: usize = 0x62_0000_2000;
pub const SYS_GUARD_TABLE: usize = 0x62_0000_6000;
pub const SYS_GUARD_REPORTS: usize = 0x62_0000_7000;
/// Where `sysinit` maps a frame for a moment (a PCI configuration page, a victim page).
pub const SCRATCH: usize = 0x60_0000_0000;
const LARGE: usize = 2 << 20;

/// What outlives the servers, so each can start again: made once, `sysinit`'s.
#[derive(Default)]
pub struct Kept {
    /// The page of requests and the disk region `blk` and `fs` share (ADR-48).
    pub blk_page: Option<Slot>,
    pub disk_region: Vec<Slot>,
    /// Each card's region, shared by its `nic` and `net`, and the cards.
    pub nic_regions: Vec<Vec<Slot>>,
    pub nic_cards: Vec<NicCard>,
    /// The IRQ handlers (`init`'s originals).
    pub ui_irq: Option<Slot>,
    pub gpio_irq: Option<Slot>,
    pub rtc_irq: Option<Slot>,
}

/// A card a `nic` drives: a PCI function, or a virtio-mmio transport (registers' address, their
/// page and IRQ handler, made once).
#[derive(Clone, Copy)]
pub enum NicCard {
    Pci(u16),
    Mmio { pa: u64, page: Slot, irq: Slot },
}

pub fn blk_page() -> &'static abi::BlkPage {
    // SAFETY: mapped at SYS_BLK_PAGE in `disk_shared` before any use; all atomics.
    unsafe { &*(SYS_BLK_PAGE as *const abi::BlkPage) }
}

pub fn dev_page() -> &'static abi::DevPage {
    // SAFETY: init's page, mapped at SYS_DEV_PAGE in `start_servers`; all atomics.
    unsafe { &*(SYS_DEV_PAGE as *const abi::DevPage) }
}

/// Points IRQ handler `irq` at the server's notification with `bit`; a copy at `slot`.
fn bind_irq_as(
    r: &mut Remote,
    p: &Built,
    irq: Slot,
    slot: usize,
    bit: u64,
) -> Result<(), SpawnError> {
    let send = r.alloc_copy(owner_of(p.index))?;
    send_only(abs(send), p.ntfn, bit)?;
    cap::<sel4::cap_type::IrqHandler>(irq)
        .irq_handler_set_notification(cap(send))
        .map_err(kernel)?;
    p.copy(slot, irq)
}

impl Sys {
    /// The servers, in their order: `dmaguard` before every driver (they call it from their
    /// start, `ui` too for its screen), `ui`, `devices`, `blk`, `usb`, then `fs`; `net` and the
    /// cards when `fs` has sent `/sbin/net`.
    pub fn start_servers(&mut self) -> Result<(), SpawnError> {
        res::with(|r| -> Result<(), SpawnError> {
            for (page, at) in [
                (si::CAP_HID_PAGE, SYS_HID_PAGE),
                (si::CAP_DEV_PAGE, SYS_DEV_PAGE),
            ] {
                map(r, ROOT, my_vspace(), page as Slot, at, Rights::RW)?;
            }
            let hw = self.hw.clone();
            self.kept.ui_irq = hw.uart_spi.map(|spi| r.irq(spi)).transpose()?;
            if let (Some((_, spi)), Some(_)) = (hw.gpio, hw.power) {
                self.kept.gpio_irq = Some(r.irq(spi)?);
            }
            // Not fatal: `devices` then has no backup for its timer.
            self.kept.rtc_irq = hw.rtc_spi.and_then(|spi| r.irq(spi).ok());
            if let Some(pcie) = &hw.pcie {
                for i in 0..4 {
                    self.pci.irqs[i] = Some(r.irq(pcie.irq + i)?);
                }
                self.pci.irq_base = pcie.irq;
            }
            Ok(())
        })?;
        self.find_mmio_nics()?;
        self.start_dmaguard()?;
        self.start_ui()?;
        self.start_devices()?;
        if let Err(e) = self.start_blk() {
            say!("blk: cannot start: {e:?}");
        }
        // Headless too: a keyboard on the VM's xHCI types into the console.
        if let Err(e) = self.start_usb() {
            say!("usb: cannot start: {e:?}");
        }
        self.start_fs()
    }

    /// The device tree's virtio-mmio transports: QEMU lists 32 whether or not a device sits
    /// behind them, so each one's registers are read (magic, device ID 1 = network), a page of
    /// them at a time. A card keeps its registers' page (several transports share one) and an
    /// IRQ handler.
    fn find_mmio_nics(&mut self) -> Result<(), SpawnError> {
        const MAGIC: u32 = 0x7472_6976; // "virt"
        let nics = self.hw.mmio_nics.clone();
        let base = |pa: u64| pa & !(PAGE as u64 - 1);
        let mut bases: Vec<u64> = Vec::new();
        for &(pa, _) in &nics {
            if !bases.contains(&base(pa)) {
                bases.push(base(pa));
            }
        }
        for b in bases {
            let page = res::with(|r| r.alloc_device(ROOT, b))?;
            let here: Vec<(u64, usize)> = nics
                .iter()
                .copied()
                .filter(|&(pa, _)| base(pa) == b)
                .collect();
            let found: Vec<bool> = Sys::on_page(page, true, |va| {
                here.iter()
                    .map(|&(pa, _)| {
                        let at = va + (pa - b) as usize;
                        // SAFETY: the page holds the transport; magic and device ID are 32-bit
                        // registers at offsets 0 and 8.
                        let read =
                            |off: usize| unsafe { ((at + off) as *const u32).read_volatile() };
                        read(0) == MAGIC && read(8) == 1
                    })
                    .collect()
            })?;
            for (&(pa, spi), _) in here.iter().zip(found).filter(|(_, net)| *net) {
                say!("virtio-mmio: network card at {pa:#x}, interrupt {spi}");
                let irq = res::with(|r| r.irq(spi))?;
                self.kept.nic_cards.push(NicCard::Mmio { pa, page, irq });
            }
        }
        Ok(())
    }

    /// `ui`: the UART's interrupt, the page of input events `usb` fills, and (desktop) `fw_cfg`
    /// for its screen, through `dmaguard`.
    pub fn start_ui(&mut self) -> Result<(), SpawnError> {
        let quirk = self.hw.uart_quirk;
        // Headless: no screen, so ui is not given the device ramfb is set up through.
        let fw_cfg = (!self.hw.headless).then_some(self.hw.fw_cfg).flatten();
        let mut strings = alloc::vec!["ui"];
        if quirk {
            strings.push("imsc-inverted");
        }
        if fw_cfg.is_some() {
            strings.push("fw-cfg");
        }
        // Latency and redraw METRIC lines: test builds only (not on a user's console).
        if self.hw.selftest {
            strings.push("metrics");
        }
        let irq = self.kept.ui_irq;
        // ADR-51: its screen through dmaguard (ramfb's record holds an address).
        let class = fw_cfg.map(|_| abi::dmaguard::RAMFB);
        let ui = self.create(Kind::Ui, &strings, class, |r, p, side| {
            let owner = owner_of(p.index);
            map_copies(
                r,
                owner,
                p.vspace,
                &[si::CAP_HID_PAGE as Slot],
                abi::usb::PAGE_AT,
            )?;
            if let (Some(pa), Some(g)) = (fw_cfg, side) {
                // The registers are dmaguard's alone; ui asks it (RAMFB_SHOW).
                let regs = r.alloc_device(ROOT, pa)?;
                r.windows[g.window].push(regs); // freed with the window
                guard_mmio(r, g, regs, pa)?;
            }
            match irq {
                Some(irq) => bind_irq_as(r, p, irq, abi::CAP_IRQ, abi::NOTIFY_IRQ),
                None => Ok(()),
            }
        })?;
        self.ui = Some(ui);
        // A usb that just ended (its end not yet handled here) cannot be reached: the next
        // one connects when it starts.
        let _ = self.connect_usb();
        self.run(ui)
    }

    /// `devices`: the RTC, the power button's GPIO, the PCIe configuration space (bus 0), its
    /// virtio-rng through `dmaguard`, and the alarms of `fs`, `net`, `usb`, `ui`.
    pub fn start_devices(&mut self) -> Result<(), SpawnError> {
        let hw = self.hw.clone();
        let power_arg = hw.power.map(|pin| alloc::format!("power={pin}"));
        let rtc_arg = self
            .kept
            .rtc_irq
            .map(|_| alloc::string::String::from("rtc-alarm"));
        let pci_args = hw.pcie.as_ref().map(|p| {
            [
                alloc::format!("pci-mmio={:#x}:{:#x}", p.mmio, p.mmio_len),
                alloc::format!("pci-irq={}", p.irq),
            ]
        });
        let strings: Vec<&str> = core::iter::once("devices")
            // Test builds: `wdtest hw` may stop the software watchdog (ADR-61).
            .chain(hw.selftest.then_some("selftest"))
            .chain(power_arg.iter().map(|s| s.as_str()))
            .chain(rtc_arg.iter().map(|s| s.as_str()))
            .chain(pci_args.iter().flatten().map(|s| s.as_str()))
            .collect();
        let (gpio_irq, rtc_irq) = (self.kept.gpio_irq, self.kept.rtc_irq);
        let ntfn_of = |s: Option<usize>| s.and_then(|i| self.procs[i].as_ref()).map(|p| p.ntfn);
        let (fs_ntfn, net_ntfn) = (ntfn_of(self.fs), ntfn_of(self.net));
        let mut ecam = Vec::new();
        let kept_ecam = self.pci.ecam.clone();
        // ADR-51: its virtio-rng goes through dmaguard.
        let class = Some(abi::dmaguard::VIRTIO_PCI);
        let devices = self.create(Kind::Devices, &strings, class, |r, p, _| {
            let owner = owner_of(p.index);
            let frame = r.alloc_device(owner, hw.rtc)?;
            map(r, owner, p.vspace, frame, abi::RTC, Rights::Device)?;
            // Its own wake-ups carry NOTIFY_TIMER.
            let _ = p.slot(abi::CAP_NOTIFICATION).delete();
            p.mint(
                abi::CAP_NOTIFICATION,
                p.ntfn,
                abi::NOTIFY_BADGE | abi::NOTIFY_TIMER,
            )?;
            if let (Some((paddr, _)), Some(irq)) = (hw.gpio, gpio_irq) {
                let frame = r.alloc_device(owner, paddr)?;
                map(r, owner, p.vspace, frame, abi::GPIO, Rights::Device)?;
                bind_irq_as(r, p, irq, abi::CAP_IRQ, abi::NOTIFY_IRQ)?;
            }
            if let Some(irq) = rtc_irq {
                bind_irq_as(r, p, irq, abi::CAP_RTC_IRQ, abi::NOTIFY_RTC)?;
            }
            if let Some(pcie) = &hw.pcie {
                // Bus 0 of the ECAM: the only bus with devices on both targets. The originals
                // are sysinit's (MAP_PCI reads BARs through them), made once, kept.
                for (k, off) in (0..abi::ECAM_SIZE).step_by(PAGE).enumerate() {
                    let frame = match kept_ecam.get(k) {
                        Some(&f) => f,
                        None => {
                            let f = r.alloc_device(ROOT, pcie.ecam + off as u64)?;
                            ecam.push(f);
                            f
                        }
                    };
                    map_copy(r, owner, p.vspace, frame, abi::ECAM + off, Rights::Device)?;
                }
            }
            if let Some(net_ntfn) = net_ntfn {
                send_only(p.slot(abi::CAP_NET_ALARM), net_ntfn, abi::NOTIFY_TIMER)?;
            }
            if let Some(fs_ntfn) = fs_ntfn {
                send_only(p.slot(abi::CAP_ALARM), fs_ntfn, abi::NOTIFY_TIMER)?;
            }
            Ok(())
        })?;
        self.pci.ecam.extend(ecam);
        self.devices = Some(devices);
        // A usb that just ended (its end not yet handled here) cannot be reached: the next
        // one connects when it starts.
        let _ = self.connect_usb();
        self.run(devices)
    }

    /// `fs`: the page of requests and the disk region it shares with `blk`, and `devices`'
    /// alarm for its write-back.
    pub fn start_fs(&mut self) -> Result<(), SpawnError> {
        let devices = self.devices.ok_or(SpawnError::NoSuchProgram)?;
        let devices_cnode = self.procs[devices].as_ref().unwrap().cnode;
        let (blk_page, region) = self.disk_shared()?;
        let mut fs_args = alloc::vec!["fs"];
        if self.hw.selftest {
            fs_args.push("--selftest");
        }
        let fs = self.create(Kind::Fs, &fs_args, None, |r, p, _| {
            let owner = owner_of(p.index);
            map_copies(r, owner, p.vspace, &[blk_page], abi::blk::PAGE_AT)?;
            map_copies(r, owner, p.vspace, &region, abi::DMA)?;
            give_send(devices_cnode, abi::CAP_ALARM, p.ntfn, abi::NOTIFY_TIMER)
        })?;
        self.fs = Some(fs);
        let wired = self.connect_blk();
        self.run(fs)?;
        wired
    }

    /// `net`: each card's region, `devices`' alarm; then the cards' drivers (started now, or,
    /// `net` started again, connected to it).
    pub fn start_net(&mut self) -> Result<(), SpawnError> {
        let devices = self.devices.ok_or(SpawnError::NoSuchProgram)?;
        let devices_cnode = self.procs[devices].as_ref().unwrap().cnode;
        // The cards devices found (DevPage), each with its shared region (made once).
        let mmio: Vec<NicCard> = self
            .kept
            .nic_cards
            .iter()
            .copied()
            .filter(|c| matches!(c, NicCard::Mmio { .. }))
            .collect();
        self.kept.nic_cards = dev_page()
            .nics
            .iter()
            .filter_map(|n| n.load(Ordering::Acquire).checked_sub(1))
            .map(|bdf| NicCard::Pci(bdf as u16))
            .chain(mmio)
            .take(abi::nic::MAX)
            .collect();
        while self.kept.nic_regions.len() < self.kept.nic_cards.len() {
            let frames = res::with(|r| -> Result<Vec<Slot>, SpawnError> {
                (0..abi::nic::SIZE / PAGE)
                    .map(|_| Ok(r.alloc(ROOT, FrameObjectType::GRANULE.blueprint())?))
                    .collect()
            })?;
            self.kept.nic_regions.push(frames);
        }
        let regions = self.kept.nic_regions.clone();
        let ports = alloc::format!("ports={}", regions.len());
        let net = self.create(Kind::Net, &["net", &ports], None, |r, p, _| {
            let owner = owner_of(p.index);
            for (i, frames) in regions.iter().enumerate() {
                let at = abi::nic::PORTS + i * abi::nic::STRIDE;
                map_copies(r, owner, p.vspace, frames, at)?;
            }
            give_send(devices_cnode, abi::CAP_NET_ALARM, p.ntfn, abi::NOTIFY_TIMER)
        })?;
        self.net = Some(net);
        // The running cards first, then net, then new cards (each runs once wired to net).
        for i in 0..self.kept.nic_cards.len() {
            if self.nics[i].is_some()
                && let Err(e) = self.connect_nic(i)
            {
                say!("nic{i}: cannot connect: {e:?}");
            }
        }
        self.run(net)?;
        for i in 0..self.kept.nic_cards.len() {
            if self.nics[i].is_none()
                && let Err(e) = self.start_nic(i)
            {
                say!("nic{i}: cannot start: {e:?}");
            }
        }
        Ok(())
    }

    /// The page of requests and the disk region `blk` and `fs` share (ADR-48), made the first
    /// time either starts and kept for good: a restart of one must not take the other's data.
    /// The region is DMA memory (physically contiguous): 2 MiB, one large page; 512 KiB on
    /// headless builds (the disk is little used), small pages of one piece.
    fn disk_shared(&mut self) -> Result<(Slot, Vec<Slot>), SpawnError> {
        if let Some(page) = self.kept.blk_page {
            return Ok((page, self.kept.disk_region.clone()));
        }
        let len = if self.hw.headless {
            512 << 10
        } else {
            abi::DMA_SIZE
        };
        let (page, frames, pa) = res::with(|r| -> Result<(Slot, Vec<Slot>, u64), SpawnError> {
            let page = r.alloc(ROOT, FrameObjectType::GRANULE.blueprint())?;
            map(r, ROOT, my_vspace(), page, SYS_BLK_PAGE, Rights::RW)?;
            let (frames, pa) = if len == LARGE {
                let frame = r.alloc(ROOT, FrameObjectType::LargePage.blueprint())?;
                (
                    alloc::vec![frame],
                    r.paddr(frame).ok_or(SpawnError::NoSuchProgram)?,
                )
            } else {
                r.piece(ROOT, len / PAGE, false)?
            };
            Ok((page, frames, pa))
        })?;
        blk_page().dma_pa.store(pa, Ordering::Relaxed);
        blk_page().dma_len.store(len as u64, Ordering::Release);
        self.kept.blk_page = Some(page);
        self.kept.disk_region = frames;
        Ok((page, self.kept.disk_region.clone()))
    }

    /// `blk` (ADR-48): it takes the disk's controller itself (`MAP_PCI`, `PCI_IRQ`):
    /// NVMe, or an SD host controller when there is no NVMe, as `blk` chooses;
    /// the page of requests at `abi::blk::PAGE_AT`, the disk region at `abi::DMA`, also its data
    /// zone in `dmaguard`.
    pub fn start_blk(&mut self) -> Result<(), SpawnError> {
        let (page, region) = self.disk_shared()?;
        let sd = !self.pci_has(0x0108) && self.pci_has(0x0805);
        let class = Some(if sd {
            abi::dmaguard::SDHCI
        } else {
            abi::dmaguard::NVME
        });
        let blk = self.create(Kind::Blk, &["blk"], class, |r, p, side| {
            let owner = owner_of(p.index);
            map_copies(r, owner, p.vspace, &[page], abi::blk::PAGE_AT)?;
            if let Some(g) = side {
                let (pa, len) = (
                    blk_page().dma_pa.load(Ordering::Relaxed),
                    blk_page().dma_len.load(Ordering::Relaxed) as usize,
                );
                let step = len / region.len();
                for (k, &frame) in region.iter().enumerate() {
                    guard_map(r, g, frame, abi::dmaguard::W_DATA + k * step, Rights::RW)?;
                }
                let w = &guard_table().windows[g.window];
                w.data_pa.store(pa, Ordering::Relaxed);
                w.data_len.store(len as u64, Ordering::Release);
            }
            Ok(map_copies(r, owner, p.vspace, &region, abi::DMA)?)
        })?;
        self.blk = Some(blk);
        let wired = self.connect_blk();
        self.run(blk)?;
        wired
    }

    /// `blk` and `fs` get send caps to each other's notification: `fs` rings the driver
    /// (requests), the driver signals `fs` (done, or ready after a restart).
    fn connect_blk(&mut self) -> Result<(), SpawnError> {
        let (Some(blk), Some(fs)) = (self.blk, self.fs) else {
            return Ok(());
        };
        let b = self.procs[blk].as_ref().unwrap();
        let f = self.procs[fs].as_ref().unwrap();
        give_send(f.cnode, abi::blk::CAP_PEER, b.ntfn, abi::blk::NOTIFY_REQ)?;
        give_send(b.cnode, abi::blk::CAP_PEER, f.ntfn, abi::blk::NOTIFY_DONE)
    }

    /// `usb` (ADR-49): the controller through `dmaguard`, the page of input events.
    pub fn start_usb(&mut self) -> Result<(), SpawnError> {
        // ADR-51: the controller goes through dmaguard.
        let class = Some(abi::dmaguard::XHCI);
        let usb = self.create(Kind::Usb, &["usb"], class, |r, p, _| {
            let owner = owner_of(p.index);
            Ok(map_copies(
                r,
                owner,
                p.vspace,
                &[si::CAP_HID_PAGE as Slot],
                abi::usb::PAGE_AT,
            )?)
        })?;
        self.usb = Some(usb);
        // A usb that just ended (its end not yet handled here) cannot be reached: the next
        // one connects when it starts.
        let _ = self.connect_usb();
        self.run(usb)
    }

    /// `usb` signals `ui` (events), `devices` signals `usb` (its timer).
    fn connect_usb(&mut self) -> Result<(), SpawnError> {
        let Some(usb) = self.usb else {
            return Ok(());
        };
        let proc = |i: usize| self.procs[i].as_ref().unwrap();
        let u = proc(usb);
        if let Some(ui) = self.ui {
            give_send(u.cnode, abi::usb::CAP_UI, proc(ui).ntfn, abi::NOTIFY_USB)?;
        }
        if let Some(devices) = self.devices {
            give_send(
                proc(devices).cnode,
                abi::CAP_USB_ALARM,
                u.ntfn,
                abi::NOTIFY_TIMER,
            )?;
        }
        Ok(())
    }

    /// Card `i`'s driver: its region, its card through `dmaguard`; a virtio-mmio card's
    /// registers and interrupt.
    pub fn start_nic(&mut self, i: usize) -> Result<(), SpawnError> {
        let card = *self
            .kept
            .nic_cards
            .get(i)
            .ok_or(SpawnError::NoSuchProgram)?;
        let bus = match card {
            NicCard::Pci(bdf) => alloc::format!("pci={bdf:x}"),
            NicCard::Mmio { pa, .. } => alloc::format!("mmio={pa:x}"),
        };
        let frames = self.kept.nic_regions[i].clone();
        let class = match card {
            NicCard::Pci(bdf) => {
                let page = *self
                    .pci
                    .ecam
                    .get(bdf as usize)
                    .ok_or(SpawnError::NoSuchProgram)?;
                // SAFETY: `at` maps the function's configuration page; vendor and device are
                // its first 32-bit register.
                let id = Sys::on_page(page, true, |at| unsafe {
                    core::ptr::read_volatile(at as *const u32)
                })?;
                match (id as u16, (id >> 16) as u16) {
                    (abi::nic::INTEL, abi::nic::IGB) => abi::dmaguard::IGB,
                    (abi::nic::INTEL, _) => abi::dmaguard::E1000,
                    _ => abi::dmaguard::VIRTIO_PCI,
                }
            }
            NicCard::Mmio { .. } => abi::dmaguard::VIRTIO_MMIO,
        };
        let nic = self.create(
            Kind::Nic(i as u8),
            &["nic", &bus],
            Some(class),
            |r, p, side| {
                let owner = owner_of(p.index);
                map_copies(r, owner, p.vspace, &frames, abi::nic::REGION)?;
                if let NicCard::Mmio { pa, page, irq } = card {
                    // Its registers, and its interrupt line (one per transport, not shared).
                    let rights = if side.is_some() {
                        Rights::DeviceRO
                    } else {
                        Rights::Device
                    };
                    map_copy(r, owner, p.vspace, page, abi::nic::MMIO, rights)?;
                    if let Some(g) = side {
                        // The transport's own address: its registers start there in the page.
                        guard_mmio(r, g, page, pa)?;
                    }
                    bind_irq_as(r, p, irq, abi::CAP_IRQ, abi::NOTIFY_IRQ)?;
                    // A line left masked by a driver that ended before acknowledging it.
                    let _ = cap::<sel4::cap_type::IrqHandler>(irq).irq_handler_ack();
                }
                Ok(())
            },
        )?;
        self.nics[i] = Some(nic);
        let wired = self.connect_nic(i);
        self.run(nic)?;
        wired
    }

    /// Card `i`'s driver and `net` get send caps to each other's notification.
    fn connect_nic(&mut self, i: usize) -> Result<(), SpawnError> {
        let (Some(nic), Some(net)) = (self.nics[i], self.net) else {
            return Ok(());
        };
        let n = self.procs[nic].as_ref().unwrap();
        let t = self.procs[net].as_ref().unwrap();
        give_send(
            t.cnode,
            abi::nic::CAP_FIRST + i,
            n.ntfn,
            abi::nic::NOTIFY_TX,
        )?;
        give_send(
            n.cnode,
            abi::nic::CAP_NET,
            t.ntfn,
            abi::nic::NOTIFY_FIRST << i,
        )
    }

    /// Runs `f` with frame `page` mapped here (at `SCRATCH`; its address is passed).
    pub fn on_page<R>(
        page: Slot,
        device: bool,
        f: impl FnOnce(usize) -> R,
    ) -> Result<R, SpawnError> {
        res::with(|r| -> Result<R, SpawnError> {
            let rights = if device { Rights::Device } else { Rights::RW };
            let copy = map_copy(r, ROOT, my_vspace(), page, SCRATCH, rights)?;
            let out = f(SCRATCH);
            cap::<sel4::cap_type::UnspecifiedPage>(copy)
                .frame_unmap()
                .map_err(kernel)?;
            r.free(copy)?;
            Ok(out)
        })
    }
}
