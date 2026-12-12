//! ADR-54: `sysinit`, which starts the system servers and holds their devices, and
//! what `init` itself still does for each server: create it (`SERVER_NEW`), give it a console,
//! sessions and the pages it shares with `init`, start it (`SERVER_RUN`), and hand `sysinit`
//! the objects it asks for (`OBJ_*`), each charged to the server it is for.

use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use abi::{PAGE, sysinit as si};
use resource::Slot;
use sel4::init_thread::slot::{IRQ_CONTROL, SMC, TCB, VSPACE};
use sel4::{CapRights, FrameObjectType, ObjectBlueprint};

use crate::kernel::{abs, cap};
use crate::process::*;
use crate::res::{self, ROOT};
use crate::vspace::{self, Rights};

static SYSINIT: &[u8] = include_bytes!(env!("SYSINIT_ELF"));

/// Where `init` maps the `SysPage`.
const INIT_SYS_PAGE: usize = 0x62_0000_8000;

/// Frees an object made for `sysinit`: a piece's frames, then its untyped (first).
fn free_all(slots: &[Slot]) -> Result<(), SpawnError> {
    res::with(|r| slots.iter().rev().try_for_each(|&s| r.free(s)))?;
    Ok(())
}

fn sys_page() -> &'static abi::SysPage {
    // SAFETY: mapped at INIT_SYS_PAGE in `start_servers` before any use; all atomics.
    unsafe { &*(INIT_SYS_PAGE as *const abi::SysPage) }
}

impl Processes {
    /// `init`'s notification, the `DevPage` (its timer, the black box) and the system log
    /// ring; then `sysinit`, given the hardware the device tree lists, starts the servers.
    pub fn start_servers(&mut self, dtb: &'static [u8]) -> Result<(), SpawnError> {
        // init's own notification, bound to its thread: its timer (restart backoff) arrives on
        // its endpoint, signalled by devices at DevPage::init_deadline.
        let (ntfn, page, sys) = res::with(|r| -> Result<(Slot, Slot, Slot), SpawnError> {
            let ntfn = r.alloc(ROOT, ObjectBlueprint::Notification)?;
            TCB.cap().tcb_bind_notification(cap(ntfn)).map_err(kernel)?;
            let page = r.alloc(ROOT, FrameObjectType::GRANULE.blueprint())?;
            vspace::map(r, ROOT, VSPACE.cap(), page, INIT_DEV_PAGE, Rights::RW)?;
            let sys = r.alloc(ROOT, FrameObjectType::GRANULE.blueprint())?;
            vspace::map(r, ROOT, VSPACE.cap(), sys, INIT_SYS_PAGE, Rights::RW)?;
            // The system log: records from now on wait there until fs runs.
            for k in 0..abi::LOG_PAGES {
                let frame = r.alloc(ROOT, FrameObjectType::GRANULE.blueprint())?;
                vspace::map(
                    r,
                    ROOT,
                    VSPACE.cap(),
                    frame,
                    INIT_LOG + k * PAGE,
                    Rights::RW,
                )?;
                self.log_frames.push(frame);
            }
            Ok((ntfn, page, sys))
        })?;
        crate::console::set_log(INIT_LOG);
        dev_page().init_deadline.store(u64::MAX, Ordering::Release);
        (self.init_ntfn, self.dev_page) = (Some(ntfn), Some(page));
        if let Some(at) = res::with(|r| r.paddr(page)) {
            log::info!(
                "black box at paddr {:#x} ({} slots: name, pid, TCB paddr)",
                at + core::mem::offset_of!(abi::DevPage, black_box) as u64,
                abi::BLACK_BOX_SLOTS
            );
        }
        let hid = self.hid_page()?;
        // sysinit reads the devices from its own copy of the device tree.
        let mut strings = alloc::vec![
            String::from("sysinit"),
            alloc::format!("dtb={:x}", dtb.len())
        ];
        for (on, flag) in [
            (crate::dtb::no_uart(), "no-uart"),
            (cfg!(feature = "headless"), "headless"),
            (cfg!(feature = "selftest"), "selftest"),
            // The test suites' build (debug, self-tests) runs the cache operations around DMA
            // on every path, coherent or not; `bench` (release) measures what users get (ADR-58).
            (cfg!(all(feature = "selftest", debug_assertions)), "dma-ops"),
        ] {
            if on {
                strings.push(String::from(flag));
            }
        }
        if dtb.len() > si::DTB_MAX {
            return Err(SpawnError::TooManyArgs);
        }
        let strs: Vec<&str> = strings.iter().map(String::as_str).collect();
        let mut signal = None;
        let sysinit = self.create_held(
            Kind::Sysinit,
            SYSINIT,
            "sysinit",
            &strs,
            PRIO_SYSINIT,
            u64::MAX,
            |r, p| {
                let owner = owner_of(p.index);
                bind_notification(r, owner, p)?;
                p.copy(abi::CAP_NOTIFICATION, p.ntfn.unwrap())?;
                // With its guard, as a root CNode: a slot's CPtr is its index, 64 bits deep.
                let guard = sel4::CNodeCapData::new(0, sel4::WORD_SIZE - si::CNODE_BITS);
                p.slot(si::CAP_CNODE)
                    .mint(&abs(p.cnode), CapRights::all(), guard.into_word())
                    .map_err(kernel)?;
                p.copy(si::CAP_VSPACE, p.vspace_slot)?;
                p.copy(si::CAP_SELF_EP, p.ep)?;
                p.copy(si::CAP_HID_PAGE, hid)?;
                p.copy(si::CAP_DEV_PAGE, page)?;
                caps::map_copies(r, owner, p.vspace, &[sys], si::PAGE_AT)?;
                for (k, chunk) in dtb.chunks(PAGE).enumerate() {
                    let frame = r.alloc(owner, FrameObjectType::GRANULE.blueprint())?;
                    fill_frame(r, frame, false, |dst| {
                        dst[..chunk.len()].copy_from_slice(chunk)
                    })?;
                    vspace::map(r, owner, p.vspace, frame, si::DTB_AT + k * PAGE, Rights::R)?;
                }
                signal = Some(send_cap(r, p.ntfn.unwrap(), si::NOTIFY_EVENTS)?);
                Ok(())
            },
        )?;
        self.sysinit = Some(sysinit);
        self.sysinit_signal = signal;
        self.run(sysinit);
        Ok(())
    }

    /// A new event for `sysinit` (`SysPage`), and its notification signalled.
    pub fn tell_sysinit(&self, kind: u32, index: usize, code: i64) {
        let pg = sys_page();
        let head = pg.head.load(Ordering::Relaxed);
        if head.wrapping_sub(pg.tail.load(Ordering::Acquire)) as usize >= si::EVENTS {
            log::error!("sysinit: event {kind} for {index} lost (ring full)");
            return;
        }
        let e = &pg.events[head as usize % si::EVENTS];
        e.kind.store(kind, Ordering::Relaxed);
        e.index.store(index as u32, Ordering::Relaxed);
        e.code.store(code, Ordering::Relaxed);
        pg.head.store(head.wrapping_add(1), Ordering::Release);
        if let Some(signal) = self.sysinit_signal {
            cap::<sel4::cap_type::Notification>(signal).signal();
        }
    }

    /// `sysinit`'s requests (`init::SERVER_NEW` .. `OBJ_FREE`).
    pub fn sysinit_op(
        &mut self,
        caller: usize,
        op: u64,
        offset: u64,
        len: u64,
    ) -> Result<u64, SpawnError> {
        let sys_cnode = self.procs[caller].as_ref().unwrap().cnode;
        let dst = |slot: u64| slot_in(sys_cnode, si::CNODE_BITS, slot as usize);
        // Objects may be charged to sysinit itself or a server it made, never anyone else.
        let owner = |i: u64| -> Result<resource::Owner, SpawnError> {
            let i = if i == si::SELF { caller } else { i as usize };
            match self.procs.get(i).and_then(Option::as_ref) {
                Some(p) if p.kind != Kind::Program => Ok(owner_of(i)),
                _ => Err(SpawnError::NoSuchProgram),
            }
        };
        match op {
            abi::init::SERVER_NEW => self.server_new(caller, offset, len as usize),
            abi::init::SERVER_RUN => {
                let index = offset as usize;
                if self
                    .procs
                    .get(index)
                    .and_then(Option::as_ref)
                    .is_none_or(|p| p.kind == Kind::Program)
                {
                    return Err(SpawnError::NoSuchProgram);
                }
                self.run(index);
                self.server_running(index);
                Ok(0)
            }
            abi::init::SERVER_DROP => {
                let index = offset as usize;
                if self
                    .procs
                    .get(index)
                    .and_then(Option::as_ref)
                    .is_none_or(|p| matches!(p.kind, Kind::Program | Kind::Sysinit))
                {
                    return Err(SpawnError::NoSuchProgram);
                }
                self.quiet = true;
                self.end(index, abi::init::KILLED);
                self.quiet = false;
                Ok(0)
            }
            // Frames (one, a device's, or a piece of them), charged to `who`, copied to
            // sysinit's slots from `first` on. Reply: physical address, init's handle above.
            abi::init::OBJ_NEW | abi::init::OBJ_DEVICE | abi::init::OBJ_PIECE => {
                let (who_i, first) = match op {
                    abi::init::OBJ_DEVICE => (len >> 32, len & 0xffff_ffff),
                    abi::init::OBJ_PIECE => (offset, len & 0xffff_ffff),
                    _ => (offset & 0xffff, len),
                };
                let who = owner(who_i)?;
                let large = match op {
                    abi::init::OBJ_PIECE => len >> 63 != 0,
                    abi::init::OBJ_NEW => offset >> 16 & 0xff == si::OBJ_LARGE_PAGE,
                    _ => false,
                };
                let page = if large {
                    FrameObjectType::LargePage
                } else {
                    FrameObjectType::GRANULE
                }
                .blueprint();
                let (s, piece) = res::with(|r| -> Result<(Slot, Vec<Slot>), SpawnError> {
                    Ok(match op {
                        abi::init::OBJ_DEVICE => (r.alloc_device(who, page, offset)?, Vec::new()),
                        abi::init::OBJ_PIECE => {
                            let f =
                                frames_in_one_piece(r, who, (len >> 32 & 0xffff) as usize, large)?;
                            (f[0], f)
                        }
                        _ => (r.alloc(who, page)?, Vec::new()),
                    })
                })?;
                let frames = if piece.is_empty() {
                    &[s][..]
                } else {
                    &piece[1..]
                };
                let copied = frames
                    .iter()
                    .enumerate()
                    .try_for_each(|(k, &f)| dst(first + k as u64).copy(&abs(f), CapRights::all()));
                let reply = res::with(|r| r.paddr(s)).unwrap_or(0) | (s as u64) << 48;
                // A piece's frames are slots of their own: freeing only its untyped left them
                // taken (init's CNode full after ~50 dmaguard restarts).
                let all = if piece.is_empty() {
                    alloc::vec![s]
                } else {
                    piece
                };
                if let Err(e) = copied {
                    free_all(&all)?;
                    return Err(kernel(e));
                }
                if who_i == si::SELF {
                    self.obj_handles.push(all);
                }
                Ok(reply)
            }
            abi::init::OBJ_IRQ => {
                let spi = offset as usize;
                let irq = match self.irqs.iter().find(|i| i.0 == spi) {
                    Some(&(_, irq)) => irq,
                    None => {
                        let irq = res::with(|r| -> Result<Slot, SpawnError> {
                            let irq = r.alloc_copy(ROOT)?;
                            IRQ_CONTROL
                                .cap()
                                .irq_control_get_trigger(spi as _, false, &abs(irq))
                                .map_err(kernel)?;
                            Ok(irq)
                        })?;
                        self.irqs.push((spi, irq));
                        irq
                    }
                };
                let d = dst(len);
                let _ = d.delete();
                d.copy(&abs(irq), CapRights::all()).map_err(kernel)?;
                Ok(0)
            }
            abi::init::OBJ_FREE => {
                let s = offset as Slot;
                let k = self
                    .obj_handles
                    .iter()
                    .position(|h| h[0] == s)
                    .ok_or(SpawnError::NoSuchProgram)?;
                free_all(&self.obj_handles.swap_remove(k))?;
                Ok(0)
            }
            abi::init::OBJ_PT => {
                let who = owner(offset)?;
                let i = if offset == si::SELF {
                    caller
                } else {
                    offset as usize
                };
                let vspace = cap(self.procs[i].as_ref().unwrap().vspace);
                res::with(|r| caps::Alloc::table(r, who, vspace, len as usize))?;
                Ok(0)
            }
            abi::init::LOG => {
                let len = (offset as usize).min(PAGE);
                // SAFETY: init's view of sysinit's session page; `len` bounded by it.
                let text = unsafe { core::slice::from_raw_parts(session(caller), len) };
                log::warn!("sysinit: {}", core::str::from_utf8(text).unwrap_or("?"));
                Ok(0)
            }
            _ => Err(SpawnError::NoSuchProgram),
        }
    }

    /// Test builds: `dmatest`'s request, for sysinit.
    #[cfg(feature = "selftest")]
    pub fn dma_test(&self, target: u64) {
        sys_page().dma.store(si::DMA_PENDING, Ordering::Release);
        self.tell_sysinit(si::EVENT_DMA_TEST, target as usize, 0);
    }

    /// Test builds: 1 the page is unchanged, 0 not, 2 not known yet (asked again later).
    #[cfg(feature = "selftest")]
    pub fn dma_check(&self) -> u64 {
        match sys_page().dma.swap(si::DMA_PENDING, Ordering::AcqRel) {
            si::DMA_UNCHANGED => 1,
            si::DMA_FAILED => 0,
            _ => {
                self.tell_sysinit(si::EVENT_DMA_CHECK, 0, 0);
                2
            }
        }
    }

    /// `SERVER_NEW`: server `code` with the arguments in `sysinit`'s session page.
    fn server_new(&mut self, caller: usize, code: u64, len: usize) -> Result<u64, SpawnError> {
        let kind = match code & 0xff {
            si::KIND_UI => Kind::Ui,
            si::KIND_DEVICES => Kind::Devices,
            si::KIND_FS => Kind::Fs,
            si::KIND_NET => Kind::Net,
            si::KIND_NIC => Kind::Nic((code >> 8 & 0xff) as u8),
            si::KIND_BLK => Kind::Blk,
            si::KIND_USB => Kind::Usb,
            si::KIND_DMAGUARD => Kind::Dmaguard,
            _ => return Err(SpawnError::NoSuchProgram),
        };
        if len > PAGE {
            return Err(SpawnError::TooManyArgs);
        }
        // SAFETY: init's view of the caller's session page; `len` checked.
        let text = unsafe { core::slice::from_raw_parts(session(caller), len) };
        let mut strings: Vec<String> = text
            .split(|&b| b == 0)
            .filter(|a| !a.is_empty())
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect();
        let net_image = self.net_image.take();
        let image: &[u8] = match kind {
            Kind::Ui => UI,
            Kind::Devices => DEVICES,
            Kind::Fs => FS,
            Kind::Nic(_) => NIC,
            Kind::Blk => BLK,
            Kind::Usb => USB,
            Kind::Dmaguard => DMAGUARD,
            Kind::Net => net_image.as_deref().ok_or(SpawnError::NoSuchProgram)?,
            Kind::Program | Kind::Sysinit => return Err(SpawnError::NoSuchProgram),
        };
        let uart = crate::console::uart_frame();
        if kind == Kind::Ui && uart == 0 {
            strings.push(String::from("no-uart"));
        }
        let ports = strings
            .iter()
            .find_map(|a| a.strip_prefix("ports=")?.parse::<u32>().ok());
        let strs: Vec<&str> = strings.iter().map(String::as_str).collect();
        let link = self.link_inputs(kind)?;
        let sys_cnode = self.procs[caller].as_ref().unwrap().cnode;
        let mut out = Linked::default();
        let memory = self.memory_of(kind);
        let index = self.create_held(
            kind,
            image,
            name_of(kind),
            &strs,
            prio_of(kind),
            memory,
            |r, p| {
                let owner = owner_of(p.index);
                let ntfn = bind_notification(r, owner, p)?;
                out = link.apply(r, p, ntfn, uart)?;
                let at = si::child(p.index);
                for (k, src) in [
                    (si::CHILD_CNODE, p.cnode),
                    (si::CHILD_VSPACE, p.vspace_slot),
                    (si::CHILD_EP, p.ep),
                    (si::CHILD_NTFN, ntfn),
                ] {
                    let d = slot_in(sys_cnode, si::CNODE_BITS, at + k);
                    let _ = d.delete();
                    d.copy(&abs(src), CapRights::all()).map_err(kernel)?;
                }
                Ok(())
            },
        );
        // Not kept once net runs: a new net gets it from fs again (`want_net`).
        if kind != Kind::Net {
            self.net_image = net_image;
        }
        let index = index?;
        self.linked(kind, index, out);
        if let (Kind::Net, Some(n)) = (kind, ports) {
            net_page().ports.store(n, Ordering::Release);
        }
        let pid = self.procs[index].as_ref().unwrap().pid;
        Ok(index as u64 | pid << 16)
    }
}

/// What `init` gives a server of each kind, read before it is built.
#[derive(Default)]
pub struct LinkInputs {
    kind: Option<Kind>,
    console: Option<(usize, Slot, Slot)>,
    devices_ep: Option<Slot>,
    fs: Option<(usize, Slot, Slot)>,
    page: Option<Slot>,
    log_frames: Vec<Slot>,
    init_ntfn: Option<Slot>,
    init_ep: Slot,
}

/// What `init` keeps of what it gave (its send caps to the server's notification).
#[derive(Default)]
pub struct Linked {
    signal: Option<Slot>,
    power: Option<Slot>,
    log: Option<Slot>,
    ui_frames: Vec<Slot>,
    fs_frames: Vec<Slot>,
}

impl LinkInputs {
    fn apply(
        &self,
        r: &mut resource::Allocator<crate::kernel::Sel4>,
        p: &mut Built,
        ntfn: Slot,
        uart: Slot,
    ) -> Result<Linked, SpawnError> {
        let owner = owner_of(p.index);
        let mut out = Linked::default();
        if let Some((ui, ui_ep, ui_vspace)) = self.console {
            out.ui_frames = console(r, p, ui, ui_ep, ui_vspace, (0, 0, false))?;
        }
        if let Some(ep) = self.devices_ep {
            p.mint(abi::CAP_DEVICES, ep, ipc::badge(p.index as u64, 0))?;
        }
        if let Some((fs, fs_ep, fs_vspace)) = self.fs {
            // Files (`/etc/network`), as root.
            p.mint(abi::CAP_FS, fs_ep, ipc::badge(p.index as u64, 0))?;
            out.fs_frames = caps::share(
                r,
                owner,
                p.vspace,
                abi::SHM_FS,
                owner_of(fs),
                cap(fs_vspace),
                abi::SESSIONS + p.index * abi::SESSION_STRIDE,
                abi::SHM_FS_SIZE,
            )?;
        }
        let map_page = |r: &mut resource::Allocator<crate::kernel::Sel4>,
                        at: usize|
         -> Result<(), SpawnError> {
            if let Some(page) = self.page {
                caps::map_copies(r, owner, p.vspace, &[page], at)?;
            }
            Ok(())
        };
        match self.kind {
            Some(Kind::Ui) => {
                map_page(r, abi::UI_PAGE)?;
                out.signal = Some(send_cap(r, ntfn, abi::NOTIFY_LOG)?);
                // The frame init printed through so far; init keeps it for panics only.
                if uart != 0 {
                    let frame = r.alloc_copy(owner)?;
                    abs(frame)
                        .copy(&abs(uart), CapRights::all())
                        .map_err(kernel)?;
                    vspace::map(r, owner, p.vspace, frame, abi::UART, Rights::Device)?;
                }
            }
            Some(Kind::Devices) => {
                map_page(r, abi::DEV_PAGE)?;
                if let Some(init_ntfn) = self.init_ntfn {
                    send_only(p.slot(abi::CAP_INIT_ALARM), init_ntfn, abi::NOTIFY_TIMER)?;
                }
                out.signal = Some(send_cap(r, ntfn, abi::NOTIFY_INIT_TIMER)?);
                devices_timer(r, p, self.init_ep)?;
                devices_watchdog(r, p, self.init_ep)?;
                // The SMC cap: devices becomes its only holder (it powers off).
                p.slot(abi::CAP_SMC)
                    .move_(&abs(SMC.cptr().bits() as Slot))
                    .map_err(kernel)?;
            }
            Some(Kind::Fs) => {
                map_page(r, abi::FS_PAGE)?;
                out.signal = Some(send_cap(r, ntfn, abi::NOTIFY_CLIENTS)?);
                out.power = Some(send_cap(r, ntfn, abi::NOTIFY_POWER)?);
                out.log = Some(send_cap(r, ntfn, abi::NOTIFY_LOG)?);
                caps::map_copies(r, owner, p.vspace, &self.log_frames, abi::LOG)?;
            }
            Some(Kind::Net) => {
                map_page(r, abi::NET_PAGE)?;
                out.signal = Some(send_cap(r, ntfn, abi::NOTIFY_CLIENTS)?);
            }
            Some(Kind::Usb) => out.signal = Some(send_cap(r, ntfn, abi::NOTIFY_CLIENTS)?),
            _ => {}
        }
        Ok(out)
    }
}

/// ADR-61: `devices`' software watchdog thread, in its address space and CSpace,
/// started by `devices`. A 1 s period at `init`'s priority (it runs whatever else is stuck), and
/// an IPC buffer of its own: it resets the machine through the SMC cap.
fn devices_watchdog(
    r: &mut resource::Allocator<crate::kernel::Sel4>,
    p: &Built,
    init_ep: Slot,
) -> Result<(), SpawnError> {
    let owner = owner_of(p.index);
    let tcb = r.alloc(owner, ObjectBlueprint::Tcb)?;
    let buffer = r.alloc(owner, FrameObjectType::GRANULE.blueprint())?;
    vspace::map(r, owner, p.vspace, buffer, abi::WATCHDOG_IPC, Rights::RW)?;
    cap::<sel4::cap_type::Tcb>(tcb)
        .tcb_configure(
            cap(p.cnode),
            sel4::CNodeCapData::new(0, sel4::WORD_SIZE - p.cnode_bits),
            p.vspace,
            abi::WATCHDOG_IPC as u64,
            cap(buffer),
        )
        .map_err(kernel)?;
    let fault = r.alloc_copy(owner)?;
    abs(fault)
        .mint(
            &abs(init_ep),
            CapRights::new(true, false, false, true),
            abi::FAULT_BADGE | p.index as u64,
        )
        .map_err(kernel)?;
    res::schedule_in(r, tcb, owner, PRIO_WATCHDOG, 200, 1_000_000, Some(fault))?;
    p.copy(abi::CAP_WATCHDOG_TCB, tcb)?;
    Ok(())
}

/// `devices`' timer thread (ADR-47), in its address space and CSpace, started by `devices` (its
/// code is there). Its context's period is set at each wake-up (`usertimer`); high priority.
fn devices_timer(
    r: &mut resource::Allocator<crate::kernel::Sel4>,
    p: &Built,
    init_ep: Slot,
) -> Result<(), SpawnError> {
    let owner = owner_of(p.index);
    let timer = r.alloc(owner, ObjectBlueprint::Tcb)?;
    cap::<sel4::cap_type::Tcb>(timer)
        .tcb_configure(
            cap(p.cnode),
            sel4::CNodeCapData::new(0, sel4::WORD_SIZE - p.cnode_bits),
            p.vspace,
            0,
            sel4::init_thread::slot::NULL.cap().cast(),
        )
        .map_err(kernel)?;
    let us = usertimer::BUDGET_US;
    let fault = r.alloc_copy(owner)?;
    abs(fault)
        .mint(
            &abs(init_ep),
            CapRights::new(true, false, false, true),
            abi::FAULT_BADGE | p.index as u64,
        )
        .map_err(kernel)?;
    let sc = res::schedule_in(r, timer, owner, PRIO_TIMER, us, 2 * us, Some(fault))?;
    let arm = r.alloc(owner, ObjectBlueprint::Notification)?;
    p.copy(abi::CAP_TIMER_TCB, timer)?;
    p.copy(abi::CAP_TIMER_SC, sc)?;
    p.copy(abi::CAP_TIMER_ARM, arm)?;
    p.slot(abi::CAP_SCHED_CONTROL)
        .copy(&abs(res::sched_control().bits() as Slot), CapRights::all())
        .map_err(kernel)?;
    Ok(())
}

impl Processes {
    fn link_inputs(&mut self, kind: Kind) -> Result<LinkInputs, SpawnError> {
        let ep_of = |i: Option<usize>| i.and_then(|i| self.procs[i].as_ref()).map(|p| p.ep);
        let mut l = LinkInputs {
            kind: Some(kind),
            init_ep: self.ep,
            ..LinkInputs::default()
        };
        if !matches!(kind, Kind::Ui | Kind::Dmaguard) {
            // Without ui there is no console to print through: not started (as before earlier
            // ); svcmgr tries again later.
            let ui = self.ui.ok_or(SpawnError::NoSuchProgram)?;
            let u = self.procs[ui].as_ref().unwrap();
            l.console = Some((ui, u.ep, u.vspace));
        }
        if matches!(
            kind,
            Kind::Fs | Kind::Net | Kind::Nic(_) | Kind::Blk | Kind::Usb
        ) {
            l.devices_ep = ep_of(self.devices);
        }
        if kind == Kind::Net
            && let Some(fs) = self.fs
        {
            let f = self.procs[fs].as_ref().unwrap();
            l.fs = Some((fs, f.ep, f.vspace));
        }
        l.init_ntfn = self.init_ntfn;
        l.page = match kind {
            Kind::Ui => Some(self.ui_page()?),
            Kind::Devices => self.dev_page,
            Kind::Fs => Some(self.fs_page()?),
            Kind::Net => Some(self.net_page()?),
            _ => None,
        };
        if kind == Kind::Fs {
            l.log_frames = self.log_frames.clone();
        }
        // The send caps to the server's last notification died with it. They are `ROOT`'s
        // copies (`send_cap`): `free` takes them off its list, `delete` would not.
        if kind == Kind::Fs && self.fs_log.is_some() {
            crate::console::set_log_signal(0);
        }
        let old = match kind {
            Kind::Ui => [self.ui_signal.take(), None, None],
            Kind::Devices => [self.dev_signal.take(), None, None],
            Kind::Fs => [
                self.fs_signal.take(),
                self.fs_power.take(),
                self.fs_log.take(),
            ],
            Kind::Net => [self.net_signal.take(), None, None],
            Kind::Usb => [self.usb_signal.take(), None, None],
            _ => [None; 3],
        };
        res::with(|r| {
            old.into_iter().flatten().for_each(|s| {
                let _ = r.free(s);
            })
        });
        Ok(l)
    }

    /// The server was built: what `init` keeps of it.
    fn linked(&mut self, kind: Kind, index: usize, out: Linked) {
        let p = self.procs[index].as_mut().unwrap();
        p.ui_frames = out.ui_frames;
        p.fs_frames = out.fs_frames;
        match kind {
            Kind::Ui => {
                self.ui_signal = out.signal;
                self.ui = Some(index);
            }
            Kind::Devices => {
                self.dev_signal = out.signal;
                self.devices = Some(index);
            }
            Kind::Fs => {
                (self.fs_signal, self.fs_power, self.fs_log) = (out.signal, out.power, out.log);
                self.fs = Some(index);
            }
            Kind::Net => {
                self.net_signal = out.signal;
                self.net = Some(index);
            }
            Kind::Usb => {
                self.usb_signal = out.signal;
                self.usb = Some(index);
            }
            _ => {}
        }
        if let Some(which) = which_of(kind) {
            if let Some(s) = self.services.iter_mut().find(|s| s.which == which) {
                s.present = true;
            }
            self.service_started(which, index);
        }
    }

    /// The server runs: programs' sessions with it (again, after a restart).
    fn server_running(&mut self, index: usize) {
        let kind = self.procs[index].as_ref().unwrap().kind;
        let restart = self.started.contains(&kind);
        if !restart {
            self.started.push(kind);
        } else if let Some(which) = which_of(kind)
            && let Some(s) = self.services.iter_mut().find(|s| s.which == which)
        {
            s.restarts += 1;
            // Slots too: a leak shows in `chaos` logs without a probe.
            let (free, pieces, root) =
                res::with(|r| (r.slots_free(), r.slots_in_pieces(), r.owner(res::ROOT)));
            log::warn!(
                "{} started again ({} restarts); slots free {free}, in pieces {pieces}, init's {} objects {} copies",
                s.name,
                s.restarts,
                root.objects,
                root.copies
            );
        }
        let result = match kind {
            Kind::Ui => {
                if let Some(signal) = self.ui_signal {
                    crate::console::hand_over(INIT_UI_PAGE, signal);
                }
                let r = if restart { self.reconnect_ui() } else { Ok(()) };
                r.and_then(|()| self.give_ui_devices())
            }
            Kind::Devices if restart => self.reconnect_devices(),
            Kind::Fs => {
                if let Some(log) = self.fs_log {
                    crate::console::set_log_signal(log);
                }
                if restart { self.reconnect_fs() } else { Ok(()) }
            }
            Kind::Net => self.reconnect_net(),
            Kind::Usb => self.usb_sessions(),
            _ => Ok(()),
        };
        if let Err(e) = result {
            log::error!("{}: reconnecting: {e:?}", name_of(kind));
        }
        if restart || matches!(kind, Kind::Net | Kind::Usb) {
            self.ready_restarted(index);
        }
    }

    /// A system server (not `sysinit`) of kind `which` must start again: `sysinit` does it.
    pub fn restart_server(&self, which: crate::services::Which) {
        use crate::services::Which;
        let code = match which {
            Which::Ui => si::KIND_UI,
            Which::Devices => si::KIND_DEVICES,
            Which::Fs => si::KIND_FS,
            Which::Net => si::KIND_NET,
            Which::Nic(i) => si::KIND_NIC | (i as u64) << 8,
            Which::Blk => si::KIND_BLK,
            Which::Usb => si::KIND_USB,
            Which::Dmaguard => si::KIND_DMAGUARD,
            Which::Login | Which::Svcmgr => return,
        };
        self.tell_sysinit(si::EVENT_START, code as usize, 0);
    }
}

pub fn which_of(kind: Kind) -> Option<crate::services::Which> {
    use crate::services::Which;
    Some(match kind {
        Kind::Ui => Which::Ui,
        Kind::Devices => Which::Devices,
        Kind::Fs => Which::Fs,
        Kind::Net => Which::Net,
        Kind::Nic(i) => Which::Nic(i),
        Kind::Blk => Which::Blk,
        Kind::Usb => Which::Usb,
        Kind::Dmaguard => Which::Dmaguard,
        Kind::Program | Kind::Sysinit => return None,
    })
}

fn name_of(kind: Kind) -> &'static str {
    match kind {
        Kind::Ui => "ui",
        Kind::Devices => "devices",
        Kind::Fs => "fs",
        Kind::Net => "net",
        Kind::Nic(_) => "nic",
        Kind::Blk => "blk",
        Kind::Usb => "usb",
        Kind::Dmaguard => "dmaguard",
        Kind::Sysinit => "sysinit",
        Kind::Program => "?",
    }
}

fn prio_of(kind: Kind) -> u8 {
    match kind {
        Kind::Ui => PRIO_UI,
        Kind::Devices => PRIO_DEVICES,
        Kind::Fs => PRIO_FS,
        Kind::Net => PRIO_NET,
        Kind::Nic(_) => PRIO_NIC,
        Kind::Blk => PRIO_BLK,
        Kind::Usb => PRIO_USB,
        Kind::Dmaguard => PRIO_GUARD,
        Kind::Sysinit => PRIO_SYSINIT,
        Kind::Program => 0,
    }
}
