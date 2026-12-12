//! Drivers' devices (ADR-24, ADR-51; in `sysinit`, ADR-54): PCI BARs through
//! the ECAM, the four INTx lines and their sharing, DMA regions, `ui`'s framebuffer.

use alloc::vec::Vec;
use core::sync::atomic::Ordering;
use core::time::Duration;

use abi::PAGE;
use caps::{Alloc, Rights, abs, cap, map, map_copy};
use resource::Slot;
use sel4::{CapRights, FrameObjectType};

use crate::bring::NicCard;
use crate::guard::{guard_map, guard_table};
use crate::res::{self, ROOT};
use crate::{
    Kind, NTFN, S, SpawnError, Sys, give_send, kernel, owner_of, say, send_cap, send_only, slot_in,
};

/// PCI command register bits.
pub const BUS_MASTER: u16 = 1 << 2;
pub const INTX_DISABLE: u16 = 1 << 10;
const LARGE: usize = 2 << 20;
/// More interrupts than this in 10 ms on a shared line is a storm: a device asserting it that no
/// driver clears (VirtualBox may keep the line up after a driver dies). `sysinit` then gives up
/// the rest of its budget before acknowledging, so the new driver that will clear the device
/// gets the CPU.
const STORM: u32 = 500;

/// The drivers of one PCIe INTx line. With one, the line signals it directly and it
/// acknowledges the line itself. With more (`shared`), the line signals `sysinit`, which signals
/// every driver; each driver's `CAP_IRQ` is then a send cap to `sysinit`'s notification (badge
/// `NOTIFY_PCI_ACK0 << (8 * line + k)`), so its "acknowledge" says it is done, and `sysinit`
/// acknowledges the line once all are (ADR-24).
#[derive(Default)]
pub struct PciLine {
    /// Process index and `sysinit`'s send cap to its notification (`NOTIFY_IRQ`), per slot `k`.
    holders: [Option<(usize, Slot)>; 8],
    shared: bool,
    /// Drivers signalled and not done yet (bit `k`).
    pending: u8,
    /// The badged send cap the line signals once shared.
    to_sys: Option<Slot>,
    window: Duration,
    count: u32,
}

#[derive(Default)]
pub struct PciState {
    /// IRQ handler caps of the four lines (`init`'s originals).
    pub irqs: [Option<Slot>; 4],
    pub irq_base: usize,
    pub lines: [PciLine; 4],
    /// The ECAM pages of bus 0 (one per function).
    pub ecam: Vec<Slot>,
}

/// ADR-60: PCI functions that cannot master the bus, as vendor | device << 16:
/// QEMU's Intel 6300ESB watchdog. Their driver maps their registers read-write without a
/// `dmaguard` window; they never get bus mastering from `sysinit` or an SMMU entry.
const NO_DMA: [u32; 1] = [0x25ab_8086];

impl Sys {
    /// `MAP_PCI`: reads the BAR from the function's configuration page, then maps its registers
    /// into the caller at its next free place (read-only with a `dmaguard` window, which maps
    /// them read-write and writes for it).
    pub fn map_pci(&mut self, index: usize, arg: u64) -> Result<usize, SpawnError> {
        let (bdf, bar) = ((arg & 0xff) as usize, (arg >> 8) as usize);
        let page = *self.pci.ecam.get(bdf).ok_or(SpawnError::NoSuchProgram)?;
        // SAFETY: `at` maps the function's configuration page; vendor and device are its first word.
        let id = Sys::on_page(page, true, |at| unsafe {
            (at as *const u32).read_volatile()
        })?;
        // A function that cannot DMA (ADR-60) needs no window: mapped read-write, no SMMU entry.
        let no_dma = NO_DMA.contains(&id);
        let side = self.guard_side(index).filter(|_| !no_dma);
        let rights = if side.is_some() {
            Rights::DeviceRO
        } else {
            Rights::Device
        };
        // Its driver: DMA allowed again (stopped when a previous driver ended); INTx comes
        // back on when it takes its line (`PCI_IRQ`).
        if !no_dma && !self.procs[index].as_ref().unwrap().pci.contains(&bdf) {
            self.procs[index].as_mut().unwrap().pci.push(bdf);
            // Its device's SMMU entry (ADR-59), made by dmaguard at the driver's next request,
            // before any doorbell.
            if let Some(g) = side {
                guard_table().windows[g.window]
                    .stream
                    .store(bdf as u64 + 1, Ordering::Release);
            }
            self.pci_command(bdf, BUS_MASTER, 0)?;
        }
        let p = self.procs[index].as_ref().unwrap();
        let (owner, vspace, va) = (owner_of(index), p.vspace, p.mmio_next);
        if bar == abi::init::PCI_CONFIG_BAR as usize {
            // The function's configuration page, for drivers that find their registers through
            // PCI capabilities (virtio).
            res::with(|r| -> Result<(), SpawnError> {
                map_copy(r, owner, cap(vspace), page, va, rights)?;
                if let Some(g) = side.filter(|g| {
                    guard_table().windows[g.window]
                        .config
                        .load(Ordering::Relaxed)
                        == 0
                }) {
                    guard_map(r, g, page, abi::dmaguard::W_CONFIG, Rights::Device)?;
                    guard_table().windows[g.window]
                        .config
                        .store(1, Ordering::Release);
                }
                Ok(())
            })?;
            self.procs[index].as_mut().unwrap().mmio_next += PAGE;
            return Ok(va);
        }
        if bar >= 6 {
            return Err(SpawnError::NoSuchProgram);
        }
        let (paddr, len) = Sys::on_page(page, true, |at| {
            let reg = (at + 0x10 + bar * 4) as *mut u32;
            // SAFETY: `at` maps the configuration page; BARs are 32-bit registers. The size
            // probe (all ones, read the mask, restore) leaves the BAR as it was.
            let (lo, mask_lo, hi, mask_hi) = unsafe {
                let lo = reg.read_volatile();
                reg.write_volatile(0xffff_ffff);
                let mask_lo = reg.read_volatile() & !0xf;
                reg.write_volatile(lo);
                let (mut hi, mut mask_hi) = (0, 0);
                if lo & 0x6 == 0x4 {
                    hi = reg.add(1).read_volatile();
                    reg.add(1).write_volatile(0xffff_ffff);
                    mask_hi = reg.add(1).read_volatile();
                    reg.add(1).write_volatile(hi);
                }
                (lo, mask_lo, hi, mask_hi)
            };
            if lo & 1 != 0 {
                return (0, 0); // I/O space
            }
            let len = if lo & 0x6 == 0x4 {
                (!((mask_hi as u64) << 32 | mask_lo as u64)).wrapping_add(1)
            } else {
                (!mask_lo).wrapping_add(1) as u64
            };
            (((hi as u64) << 32 | lo as u64) & !0xf, len)
        })?;
        if paddr == 0 || len == 0 || side.is_some() && len > abi::dmaguard::BAR_SPAN as u64 {
            return Err(SpawnError::NoSuchProgram);
        }
        res::with(|r| -> Result<(), SpawnError> {
            for off in (0..len as usize).step_by(PAGE) {
                let pa = paddr + off as u64;
                let Some(g) = side else {
                    let frame = r.alloc_device(owner, pa)?;
                    map(r, owner, cap(vspace), frame, va + off, rights)?;
                    continue;
                };
                // Windowed: the frame is sysinit's (dmaguard keeps its mapping until the
                // window is dropped), the driver maps a copy.
                use abi::dmaguard as d;
                let frame = r.alloc_device(ROOT, pa)?;
                r.windows[g.window].push(frame);
                map_copy(r, owner, cap(vspace), frame, va + off, rights)?;
                guard_map(
                    r,
                    g,
                    frame,
                    d::W_BAR + bar * d::BAR_SPAN + off,
                    Rights::Device,
                )?;
            }
            Ok(())
        })?;
        if let Some(g) = side {
            let w = &guard_table().windows[g.window];
            w.bar_pa[bar].store(paddr, Ordering::Relaxed);
            w.bar_len[bar].store(len, Ordering::Release);
        }
        self.procs[index].as_mut().unwrap().mmio_next += (len as usize).next_multiple_of(PAGE);
        Ok(va)
    }

    /// Sets and clears bits of PCI function `bdf`'s command register: `INTX_DISABLE` (a driver
    /// that ends may leave its device asserting a line it shares) and `BUS_MASTER` (DMA).
    pub fn pci_command(&self, bdf: usize, set: u16, clear: u16) -> Result<(), SpawnError> {
        let page = *self.pci.ecam.get(bdf).ok_or(SpawnError::NoSuchProgram)?;
        Sys::on_page(page, true, |at| {
            let command = (at + 4) as *mut u16;
            // SAFETY: `at` maps the function's configuration page; the command register is 16
            // bits at offset 4.
            unsafe {
                let v = command.read_volatile();
                command.write_volatile(v & !clear | set);
            }
        })
    }

    /// whether a function of bus 0 has class `class` (base and subclass).
    pub fn pci_has(&self, class: u16) -> bool {
        self.pci.ecam.iter().any(|&page| {
            let mut found = false;
            let _ = Sys::on_page(page, true, |at| {
                // SAFETY: `at` maps the function's configuration page; the class code is the
                // 32-bit word at offset 8 (revision, interface, subclass, base class).
                let word = unsafe { ((at + 8) as *const u32).read_volatile() };
                found = (word >> 16) as u16 == class;
            });
            found
        })
    }

    /// `PCI_IRQ`: INTx line `spi` for the caller (its `CAP_IRQ`, signals with `NOTIFY_IRQ`).
    /// The first driver of a line gets the line directly; a second one makes it shared.
    pub fn pci_irq(&mut self, index: usize, spi: u64) -> Result<(), SpawnError> {
        let line = (spi as usize)
            .checked_sub(self.pci.irq_base)
            .filter(|&i| i < 4)
            .ok_or(SpawnError::NoSuchProgram)?;
        let p = self.procs[index].as_ref().unwrap();
        let (owner, cnode, ntfn) = (owner_of(index), p.cnode, p.ntfn);
        let irq = self.pci.irqs[line].ok_or(SpawnError::NoSuchProgram)?;
        let l = &mut self.pci.lines[line];
        if let Some(k) = l
            .holders
            .iter()
            .position(|h| h.is_some_and(|(i, _)| i == index))
        {
            l.holders[k] = None; // asked again: start over
        }
        let k = l
            .holders
            .iter()
            .position(Option::is_none)
            .ok_or(SpawnError::TooManyProcesses)?;
        let others: Vec<(usize, usize)> = l
            .holders
            .iter()
            .enumerate()
            .filter_map(|(j, h)| h.map(|(i, _)| (j, i)))
            .collect();
        let shared = l.shared || !others.is_empty();
        let switching = shared && !l.shared;
        let to_sys = l.to_sys;
        let other_cnodes: Vec<(usize, Slot)> = others
            .iter()
            .filter_map(|&(j, i)| Some((j, self.procs[i].as_ref()?.cnode)))
            .collect();
        // A driver's IRQ cap on a shared line: its "acknowledge" signals sysinit instead.
        let ack_cap = |cnode: Slot, k: usize| {
            give_send(
                cnode,
                abi::CAP_IRQ,
                NTFN,
                abi::NOTIFY_PCI_ACK0 << (8 * line + k),
            )
        };
        let (send, new_to_sys) = res::with(|r| -> Result<(Slot, Option<Slot>), SpawnError> {
            let send = r.alloc_copy(owner)?;
            send_only(abs(send), ntfn, abi::NOTIFY_IRQ)?;
            if !shared {
                cap::<sel4::cap_type::IrqHandler>(irq)
                    .irq_handler_set_notification(cap(send))
                    .map_err(kernel)?;
                let slot = slot_in(cnode, S, abi::CAP_IRQ);
                let _ = slot.delete();
                slot.copy(&abs(irq), CapRights::all()).map_err(kernel)?;
                return Ok((send, None));
            }
            let mut new_to_sys = None;
            if switching {
                let t = match to_sys {
                    Some(t) => t,
                    None => {
                        let t = send_cap(r, NTFN, abi::NOTIFY_PCI_LINE0 << line)?;
                        new_to_sys = Some(t);
                        t
                    }
                };
                cap::<sel4::cap_type::IrqHandler>(irq)
                    .irq_handler_set_notification(cap(t))
                    .map_err(kernel)?;
                for &(j, c) in &other_cnodes {
                    ack_cap(c, j)?;
                }
            }
            ack_cap(cnode, k)?;
            Ok((send, new_to_sys))
        })?;
        let l = &mut self.pci.lines[line];
        if new_to_sys.is_some() {
            l.to_sys = new_to_sys;
        }
        l.holders[k] = Some((index, send));
        if switching {
            l.shared = true;
            l.pending = 0;
        }
        // No driver busy with the line: unmask it. When switching, the first driver may have been
        // about to acknowledge through the cap just replaced; and a line that fired while it had
        // no driver (all ended together: a dmaguard restart) stayed masked, with nobody to
        // acknowledge it (chaos-one dmaguard: blk never heard its NVMe again). A line still
        // asserted fires again.
        if l.pending == 0 {
            let _ = cap::<sel4::cap_type::IrqHandler>(irq).irq_handler_ack();
        }
        if shared {
            say!(
                "pci: INTx line {spi} shared by {} drivers",
                others.len() + 1
            );
        }
        // Its devices may interrupt again (disabled when a previous driver ended).
        let bdfs = self.procs[index].as_ref().unwrap().pci.clone();
        for bdf in bdfs {
            self.pci_command(bdf, 0, INTX_DISABLE)?;
        }
        Ok(())
    }

    /// Driver `k` of shared line `line` is done (or gone): once all are, the line is
    /// acknowledged and can fire again.
    fn pci_done(&mut self, line: usize, k: usize) {
        let l = &mut self.pci.lines[line];
        if !l.shared || l.pending & (1 << k) == 0 {
            return;
        }
        l.pending &= !(1 << k);
        if l.pending != 0 {
            return;
        }
        let now = libos::now();
        if now.saturating_sub(l.window) > Duration::from_millis(10) {
            (l.window, l.count) = (now, 0);
        }
        l.count += 1;
        if l.count == STORM {
            say!(
                "pci: interrupt storm on line {}; slowed down",
                self.pci.irq_base + line
            );
        }
        if l.count >= STORM {
            // shortcut: the rest of this period (MCS) instead of a 1 ms timer; enough for the
            // driver that clears the device to run.
            sel4::r#yield();
        }
        if let Some(irq) = self.pci.irqs[line] {
            let _ = cap::<sel4::cap_type::IrqHandler>(irq).irq_handler_ack();
        }
    }

    /// A shared line fired (every driver signalled), or drivers acknowledged.
    pub fn pci_notified(&mut self, bits: u64) {
        for line in 0..4 {
            if bits & (abi::NOTIFY_PCI_LINE0 << line) != 0 {
                let l = &mut self.pci.lines[line];
                for (k, holder) in l.holders.iter().enumerate() {
                    if let Some((_, send)) = holder {
                        l.pending |= 1 << k;
                        cap::<sel4::cap_type::Notification>(*send).signal();
                    }
                }
            }
            for k in 0..8 {
                if bits & (abi::NOTIFY_PCI_ACK0 << (8 * line + k)) != 0 {
                    self.pci_done(line, k);
                }
            }
        }
    }

    /// Server `index` ended: a shared line it had not finished with must not stay masked; a
    /// virtio-mmio card (no bus-master bit) is reset, which stops its DMA.
    pub fn pci_ended(&mut self, index: usize, kind: Kind) {
        for line in 0..4 {
            for k in 0..8 {
                if self.pci.lines[line].holders[k].is_some_and(|(h, _)| h == index) {
                    self.pci.lines[line].holders[k] = None;
                    self.pci_done(line, k);
                }
            }
        }
        if let Kind::Nic(i) = kind
            && let Some(&NicCard::Mmio { pa, page, .. }) = self.kept.nic_cards.get(i as usize)
        {
            let off = pa as usize & (PAGE - 1);
            // SAFETY: the page holds the transport; Status is a 32-bit register at 0x70.
            let reset = |va: usize| unsafe { ((va + off + 0x70) as *mut u32).write_volatile(0) };
            let _ = Sys::on_page(page, true, reset);
        }
    }

    /// `DMA_ALLOC`: `len` bytes of physically contiguous memory mapped at `abi::DMA`; its
    /// address. `sysinit`'s, freed once the driver ended and its device was stopped. 2 MiB: one
    /// large page; less: a piece of small pages.
    pub fn dma_alloc(&mut self, index: usize, len: u64) -> Result<u64, SpawnError> {
        if len == 0 || len > abi::DMA_SIZE as u64 {
            return Err(SpawnError::TooManyArgs);
        }
        let p = self.procs[index].as_ref().unwrap();
        let (owner, vspace) = (owner_of(index), p.vspace);
        let len = (len as usize).next_multiple_of(PAGE);
        let side = self.guard_side(index);
        let (frames, pa, step) = res::with(|r| -> Result<(Vec<Slot>, u64, usize), SpawnError> {
            let (frames, pa, step) = if len > LARGE / 2 {
                let frame = r.alloc(ROOT, FrameObjectType::LargePage.blueprint())?;
                let pa = r.paddr(frame).ok_or(SpawnError::NoSuchProgram)?;
                (alloc::vec![frame], pa, LARGE)
            } else {
                let (frames, pa) = r.piece(ROOT, len / PAGE, false)?;
                (frames, pa, PAGE)
            };
            for (k, &frame) in frames.iter().enumerate() {
                map_copy(
                    r,
                    owner,
                    cap(vspace),
                    frame,
                    abi::DMA + k * step,
                    Rights::RW,
                )?;
                if let Some(g) = side {
                    guard_map(r, g, frame, abi::dmaguard::W_DATA + k * step, Rights::RW)?;
                }
            }
            Ok((frames, pa, step))
        })?;
        if let Some(g) = side {
            let w = &guard_table().windows[g.window];
            w.data_pa.store(pa, Ordering::Relaxed);
            w.data_len
                .store((frames.len() * step) as u64, Ordering::Release);
        }
        self.procs[index].as_mut().unwrap().dma.extend(frames);
        Ok(pa)
    }

    /// `FRAMEBUFFER`: one piece of large pages, so the framebuffer is physically contiguous;
    /// `sysinit`'s. The previous one is freed first.
    pub fn framebuffer(&mut self, index: usize, len: usize) -> Result<u64, SpawnError> {
        if len == 0 || len > abi::FRAMEBUFFER_MAX {
            return Err(SpawnError::TooManyArgs);
        }
        let p = self.procs[index].as_mut().unwrap();
        let (owner, vspace) = (owner_of(index), cap(p.vspace));
        let old = core::mem::take(&mut p.display);
        let (frames, pa) = res::with(|r| -> Result<(Vec<Slot>, u64), SpawnError> {
            for s in old {
                let _ = r.free_object(s);
            }
            let (frames, pa) = r.piece(ROOT, len.div_ceil(LARGE), true)?;
            for (k, &frame) in frames.iter().enumerate() {
                map_copy(
                    r,
                    owner,
                    vspace,
                    frame,
                    abi::FRAMEBUFFER + k * LARGE,
                    Rights::RW,
                )?;
            }
            Ok((frames, pa))
        })?;
        let p = self.procs[index].as_mut().unwrap();
        p.display = frames;
        // ADR-51: ui's data zone in dmaguard is its framebuffer (never mapped
        // there: dmaguard only checks that ramfb's record points into it).
        if let Some(w) = p.window {
            let w = &guard_table().windows[w];
            w.data_pa.store(pa, Ordering::Relaxed);
            w.data_len.store(len as u64, Ordering::Release);
        }
        Ok(pa)
    }
}
