//! `dmaguard`'s windows (ADR-51), from `init` to `sysinit` in ADR-54. Everything
//! mapped into a window (the control zone, BARs, DMA regions) is `sysinit`'s, so a driver that
//! ends takes nothing away from `dmaguard`: the window is dropped first, then freed.

use core::sync::atomic::Ordering;

use abi::PAGE;
use abi::dmaguard as d;
use alloc::vec::Vec;
use caps::{Alloc, Rights, abs, cap, map, map_copy};
use ipc::{Op, Request};
use resource::Slot;
use sel4::{CapRights, FrameObjectType};

use crate::bring::{SYS_GUARD_REPORTS, SYS_GUARD_TABLE};
use crate::res::{self, ROOT, Remote};
use crate::{Built, Kind, NTFN, SpawnError, Sys, kernel, my_vspace, owner_of, say, send_only};

/// The current `dmaguard`, `sysinit`'s cap to it (badge handle 1: `DROP`), and the table and
/// reports pages (made once, kept).
/// The SMMU's table memory and its register frames.
pub type SmmuFrames = (Vec<Slot>, Vec<Slot>);

#[derive(Default)]
pub struct GuardState {
    pub guard: Option<usize>,
    pub call: Option<Slot>,
    pub pages: Option<(Slot, Slot)>,
    /// ADR-59: the SMMU's table memory and register frames, made once and kept;
    /// and the SMMU state last logged (`Reports::smmu`).
    pub smmu: Option<SmmuFrames>,
    pub smmu_said: u32,
}

/// A window of the current `dmaguard`, for a driver being built.
#[derive(Clone, Copy)]
pub struct GuardSide {
    pub vspace: Slot,
    pub ep: Slot,
    pub owner: resource::Owner,
    pub window: usize,
}

pub fn guard_table() -> &'static d::Table {
    // SAFETY: mapped in `guard_pages` before any window is used; all atomics.
    unsafe { &*(SYS_GUARD_TABLE as *const d::Table) }
}

fn reports() -> &'static d::Reports {
    // SAFETY: as `guard_table`.
    unsafe { &*(SYS_GUARD_REPORTS as *const d::Reports) }
}

/// Maps a copy of `src` at `at` in `dmaguard`'s window `g.window`; page tables are
/// `dmaguard`'s, the copy `sysinit`'s (dropped with the window).
pub fn guard_map(
    r: &mut Remote,
    g: GuardSide,
    src: Slot,
    at: usize,
    rights: Rights,
) -> Result<(), SpawnError> {
    let copy = r.alloc_copy(ROOT)?;
    abs(copy)
        .copy(&abs(src), CapRights::all())
        .map_err(kernel)?;
    r.windows[g.window].push(copy);
    let va = d::WINDOWS + g.window * d::WINDOW + at;
    map(r, g.owner, cap(g.vspace), copy, va, rights)?;
    Ok(())
}

/// Maps device page `page` as the registers of window `g.window` (`BAR_MMIO`), which start at
/// `pa` in it.
pub fn guard_mmio(r: &mut Remote, g: GuardSide, page: Slot, pa: u64) -> Result<(), SpawnError> {
    guard_map(
        r,
        g,
        page,
        d::W_BAR + d::BAR_MMIO * d::BAR_SPAN,
        Rights::Device,
    )?;
    let w = &guard_table().windows[g.window];
    w.bar_pa[d::BAR_MMIO].store(pa, Ordering::Relaxed);
    w.bar_len[d::BAR_MMIO].store(PAGE as u64, Ordering::Release);
    Ok(())
}

/// Opens window `g.window` for driver `p` while it is built: its `CAP_GUARD`, and its control
/// zone (read-write in `dmaguard`, read-only in the driver at `CONTROL`), one piece.
pub fn open_window(r: &mut Remote, p: &Built, g: GuardSide, class: u64) -> Result<(), SpawnError> {
    let owner = owner_of(p.index);
    p.mint(d::CAP_GUARD, g.ep, ipc::badge(p.index as u64, 0))?;
    // Its own VSpace, for the cache operations around DMA (ADR-58).
    p.copy(abi::CAP_VSPACE_SELF, p.vspace.bits() as Slot)?;
    let (frames, pa) = r.piece(ROOT, d::control_size(class) / PAGE, false)?;
    r.windows[g.window].extend_from_slice(&frames);
    for (k, &frame) in frames.iter().enumerate() {
        map_copy(r, owner, p.vspace, frame, d::CONTROL + k * PAGE, Rights::R)?;
        guard_map(r, g, frame, d::W_CONTROL + k * PAGE, Rights::RW)?;
    }
    let w = &guard_table().windows[g.window];
    w.class.store(class, Ordering::Relaxed);
    w.control_pa.store(pa, Ordering::Relaxed);
    w.control_len
        .store(d::control_size(class) as u64, Ordering::Relaxed);
    w.data_len.store(0, Ordering::Relaxed);
    w.config.store(0, Ordering::Relaxed);
    w.stream.store(0, Ordering::Relaxed);
    for b in 0..d::BARS {
        w.bar_len[b].store(0, Ordering::Relaxed);
    }
    w.generation.fetch_add(1, Ordering::Relaxed);
    w.client.store(p.index as u64 + 1, Ordering::Release);
    Ok(())
}

impl Sys {
    /// The window table and the reports page, made once and kept.
    fn guard_pages(&mut self) -> Result<(Slot, Slot), SpawnError> {
        if let Some(pages) = self.guard.pages {
            return Ok(pages);
        }
        let pages = res::with(|r| -> Result<(Slot, Slot), SpawnError> {
            let table = r.alloc(ROOT, FrameObjectType::GRANULE.blueprint())?;
            map(r, ROOT, my_vspace(), table, SYS_GUARD_TABLE, Rights::RW)?;
            let reports = r.alloc(ROOT, FrameObjectType::GRANULE.blueprint())?;
            map(r, ROOT, my_vspace(), reports, SYS_GUARD_REPORTS, Rights::RW)?;
            Ok((table, reports))
        })?;
        self.guard.pages = Some(pages);
        Ok(pages)
    }

    /// ADR-59: the SMMU's registers and the memory for its tables, made once and
    /// kept: a new `dmaguard` sets the SMMU up again from scratch. `None`: no SMMU.
    fn smmu_pages(&mut self) -> Result<Option<SmmuFrames>, SpawnError> {
        let Some(regs_pa) = self.hw.smmu else {
            return Ok(None);
        };
        if self.guard.smmu.is_none() {
            let (mem, pa, regs) = res::with(|r| -> Result<_, SpawnError> {
                let (mem, pa) = r.piece(ROOT, d::SMMU_PAGES, false)?;
                let regs = (0..d::SMMU_REGS_LEN / PAGE)
                    .map(|k| r.alloc_device(ROOT, regs_pa + (k * PAGE) as u64))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok((mem, pa, regs))
            })?;
            let t = guard_table();
            t.smmu_pa.store(pa, Ordering::Relaxed);
            t.smmu_pages.store(d::SMMU_PAGES as u64, Ordering::Release);
            self.guard.smmu = Some((mem, regs));
        }
        Ok(self.guard.smmu.clone())
    }

    /// Starts `dmaguard`: the table read-only, the reports page, a send cap to `sysinit`'s
    /// notification. A new one knows no window: `guard_ended` ends the drivers of the last.
    pub fn start_dmaguard(&mut self) -> Result<(), SpawnError> {
        let (table, reports) = self.guard_pages()?;
        let smmu = self.smmu_pages()?;
        // Test builds: it honours `Table::bypass` (`dmatest smmu`).
        let args: &[&str] = if self.hw.selftest {
            &["dmaguard", "selftest"]
        } else {
            &["dmaguard"]
        };
        let guard = self.create(Kind::Dmaguard, args, None, |r, p, _| {
            let owner = owner_of(p.index);
            let copy = r.alloc_copy(owner)?;
            abs(copy)
                .copy(&abs(table), CapRights::read_only())
                .map_err(kernel)?;
            map(r, owner, p.vspace, copy, d::TABLE_AT, Rights::R)?;
            caps::map_copies(r, owner, p.vspace, &[reports], d::REPORTS_AT)?;
            if let Some((mem, regs)) = &smmu {
                for (k, &frame) in regs.iter().enumerate() {
                    map_copy(
                        r,
                        owner,
                        p.vspace,
                        frame,
                        d::SMMU_REGS_AT + k * PAGE,
                        Rights::Device,
                    )?;
                }
                caps::map_copies(r, owner, p.vspace, mem, d::SMMU_MEM_AT)?;
            }
            // Its own VSpace: it cleans the control objects it writes (ADR-58).
            p.copy(abi::CAP_VSPACE_SELF, p.vspace.bits() as Slot)?;
            send_only(p.slot(d::CAP_REPORT), NTFN, d::NOTIFY_REPORT)
        })?;
        let ep = self.procs[guard].as_ref().unwrap().ep;
        if let Some(old) = self.guard.call.take() {
            let _ = res::delete(old);
        }
        let call = res::with(|r| -> Result<Slot, SpawnError> {
            let call = r.alloc_copy(ROOT)?;
            abs(call)
                .mint(&abs(ep), CapRights::all(), ipc::badge(0, 1))
                .map_err(kernel)?;
            Ok(call)
        })?;
        self.guard.call = Some(call);
        self.guard.guard = Some(guard);
        self.run(guard)
    }

    /// `dmaguard` ended: its drivers' windows went with it. They end too, `ui` last (the
    /// desktop's drivers start again through it), and start again with new windows.
    pub fn guard_ended(&mut self) {
        self.guard.guard = None;
        let mut guarded: alloc::vec::Vec<(bool, u64)> = self
            .procs
            .iter()
            .flatten()
            .filter(|p| p.window.is_some())
            .map(|p| (p.kind == Kind::Ui, p.pid))
            .collect();
        guarded.sort();
        for (_, pid) in guarded {
            let _ = libos::sys::kill(pid);
            // Started again at once (the new dmaguard first), while ui still runs: the next
            // ones need its console.
            self.events();
        }
    }

    /// Window `window` of the current `dmaguard`.
    fn side(&self, window: usize) -> Option<GuardSide> {
        let g = self.guard.guard?;
        let gp = self.procs[g].as_ref()?;
        Some(GuardSide {
            ep: gp.ep,
            vspace: gp.vspace,
            owner: owner_of(g),
            window,
        })
    }

    /// A free window, for a driver about to be built (`open_window`).
    pub fn free_window(&self) -> Option<GuardSide> {
        let window = (0..d::DRIVERS)
            .find(|&w| guard_table().windows[w].client.load(Ordering::Acquire) == 0)?;
        self.side(window)
    }

    /// Process `index`'s window, for mapping more of it into `dmaguard`.
    pub fn guard_side(&self, index: usize) -> Option<GuardSide> {
        self.side(self.procs[index].as_ref()?.window?)
    }

    /// Process `index` drives a device through window `side` (if any) of the current
    /// `dmaguard`.
    pub fn set_window(&mut self, index: usize, side: Option<GuardSide>) {
        let guard_pid = self
            .guard
            .guard
            .and_then(|g| self.procs[g].as_ref())
            .map_or(0, |g| g.pid);
        let p = self.procs[index].as_mut().unwrap();
        (p.window, p.window_guard) = (side.map(|g| g.window), guard_pid);
    }

    /// Window `w`'s driver ended. The table says so first (`dmaguard` refuses its requests from
    /// then on), then `DROP` waits for any request of it `dmaguard` is still handling (and lets
    /// it tidy up: NVMe's queues deleted); then what the window held is freed. A window a
    /// previous `dmaguard` opened needs no `DROP` (it went with that one).
    pub fn drop_window(&mut self, w: usize, opened_by: u64) {
        let t = &guard_table().windows[w];
        t.client.store(0, Ordering::Release);
        let current = self
            .guard
            .guard
            .and_then(|g| self.procs[g].as_ref())
            .map(|g| g.pid);
        if let (Some(pid), Some(call)) = (current, self.guard.call)
            && pid == opened_by
        {
            let (label, words) = Request {
                op: Op::Control,
                handle: d::DROP,
                offset: w as u64,
                len: 0,
            }
            .encode();
            cap::<sel4::cap_type::Endpoint>(call)
                .call_with_mrs(sel4::MessageInfo::new(label, 0, 0, words.len()), words);
        }
        for b in 0..d::BARS {
            t.bar_pa[b].store(0, Ordering::Relaxed);
            t.bar_len[b].store(0, Ordering::Relaxed);
        }
        t.config.store(0, Ordering::Relaxed);
        t.stream.store(0, Ordering::Relaxed);
        t.data_len.store(0, Ordering::Relaxed);
        res::with(|r| {
            for s in core::mem::take(&mut r.windows[w]) {
                let _ = r.free_object(s);
            }
        });
    }

    /// `dmaguard` refused a driver's request (`NOTIFY_REPORT`): the driver ends, and starts
    /// again as after a crash.
    pub fn guard_reports(&mut self) {
        const WHAT: [&str; 5] = [
            "a buffer outside its zone",
            "not one of its control objects",
            "a kind not allowed",
            "a field out of range",
            "its device reached outside its zones (SMMU)",
        ];
        let rp = reports();
        let smmu = rp.smmu.load(Ordering::Acquire);
        if smmu != self.guard.smmu_said {
            self.guard.smmu_said = smmu;
            match smmu {
                d::SMMU_ON => {
                    say!("dmaguard: SMMU on: each PCI device reaches only its driver's zones")
                }
                _ => say!("dmaguard: the SMMU did not start; PCI devices cannot reach memory"),
            }
        }
        loop {
            let tail = rp.tail.load(Ordering::Relaxed);
            if tail == rp.head.load(Ordering::Acquire) {
                break;
            }
            let rec = &rp.records[tail as usize % d::REPORTS];
            let (w, what, value) = (
                rec.window.load(Ordering::Relaxed) as usize,
                rec.what.load(Ordering::Relaxed) as usize,
                rec.value.load(Ordering::Relaxed),
            );
            rp.tail.store(tail.wrapping_add(1), Ordering::Release);
            let Some(p) = self.procs.iter().flatten().find(|p| p.window == Some(w)) else {
                continue;
            };
            if what == 4 {
                say!(
                    "dmaguard: pid {} ({}): its device reached {value:#x}, outside its zones; the SMMU blocked it; killed",
                    p.pid,
                    p.name()
                );
            } else {
                say!(
                    "dmaguard: pid {} ({}): DMA request refused ({}, {value:#x}); killed",
                    p.pid,
                    p.name(),
                    WHAT.get(what).copied().unwrap_or("?")
                );
            }
            let _ = libos::sys::kill(p.pid);
        }
    }
}

/// A page's checksum (`dmatest`'s victim page).
fn page_sum(va: usize) -> u64 {
    (0..PAGE / 8).fold(0u64, |s, k| {
        // SAFETY: the page is mapped at `va` for the call.
        s.rotate_left(1) ^ unsafe { ((va + 8 * k) as *const u64).read_volatile() }
    })
}

impl Sys {
    /// Test builds (`init::DMA_TEST`): a page of sysinit's with a pattern; a driver (0 the first
    /// card's `nic`, 1 `blk`, 2 `usb`) is told to have its device reach it, which dmaguard must
    /// refuse (it then ends the driver).
    pub fn dma_test(&mut self, target: u64) {
        use crate::bring::blk_page;
        let result = (|| -> Result<(), SpawnError> {
            let card = (0..self.nics.len()).find(|&i| self.nics[i].is_some());
            let driver = match target {
                0 => card.and_then(|i| self.nics[i]),
                // 3 (ADR-59): blk, with dmaguard's check skipped: only the SMMU.
                1 | 3 => self.blk,
                2 => self.usb,
                _ => None,
            }
            .ok_or(SpawnError::NoSuchProgram)?;
            if target == 3 {
                let w = self.procs[driver].as_ref().and_then(|p| p.window);
                let w = w
                    .filter(|_| self.hw.smmu.is_some())
                    .ok_or(SpawnError::NoSuchProgram)?;
                guard_table().bypass.store(w as u64 + 1, Ordering::Release);
            }
            let ntfn = self.procs[driver]
                .as_ref()
                .ok_or(SpawnError::NoSuchProgram)?
                .ntfn;
            let (victim, pa) = res::with(|r| -> Result<(Slot, u64), SpawnError> {
                let frame = r.alloc(ROOT, FrameObjectType::GRANULE.blueprint())?;
                Ok((frame, r.paddr(frame).ok_or(SpawnError::NoSuchProgram)?))
            })?;
            let sum = Sys::on_page(victim, false, |va| {
                for k in 0..PAGE / 8 {
                    // SAFETY: the victim page, mapped at `va` for this call.
                    unsafe {
                        ((va + 8 * k) as *mut u64).write_volatile(0x9e37_79b9_7f4a_7c15 ^ k as u64)
                    };
                }
                page_sum(va)
            })?;
            match (target, card) {
                (0, Some(i)) => Sys::on_page(self.kept.nic_regions[i][0], false, |va| {
                    // SAFETY: the card's NicPage (the region's first page); all atomics.
                    unsafe { &*(va as *const abi::NicPage) }
                        .attack
                        .store(pa, Ordering::Release)
                })?,
                (1 | 3, _) => blk_page().attack.store(pa, Ordering::Release),
                _ => Sys::on_page(abi::sysinit::CAP_HID_PAGE as Slot, false, |va| {
                    // SAFETY: init's HidPage; all atomics.
                    unsafe { &*(va as *const abi::HidPage) }
                        .attack
                        .store(pa, Ordering::Release)
                })?,
            }
            res::with(|r| -> Result<(), SpawnError> {
                let send = crate::send_cap(r, ntfn, abi::NOTIFY_ATTACK)?;
                cap::<sel4::cap_type::Notification>(send).signal();
                r.free(send)?;
                Ok(())
            })?;
            self.dma_victim = Some((victim, sum));
            Ok(())
        })();
        if let Err(e) = result {
            say!("dmatest {target}: {e:?}");
            crate::page()
                .dma
                .store(abi::sysinit::DMA_FAILED, Ordering::Release);
        }
    }

    /// Test builds (`init::DMA_CHECK`): whether the victim page is as `dma_test` left it.
    pub fn dma_check(&mut self) {
        guard_table().bypass.store(0, Ordering::Release);
        let Some((victim, sum)) = self.dma_victim.take() else {
            crate::page()
                .dma
                .store(abi::sysinit::DMA_FAILED, Ordering::Release);
            return;
        };
        let now = Sys::on_page(victim, false, page_sum).ok();
        res::with(|r| _ = r.free_object(victim));
        let result = if now == Some(sum) {
            abi::sysinit::DMA_UNCHANGED
        } else {
            abi::sysinit::DMA_FAILED
        };
        crate::page().dma.store(result, Ordering::Release);
    }
}
