//! `sysinit` (ADR-54): starts the system servers and drivers for `init`, and holds
//! what they drive: device registers, interrupt lines, DMA regions, `dmaguard`'s windows. `init`
//! creates each server (`SERVER_NEW`: its image, threads, scheduling context, sessions and the
//! pages `init` shares with it) and starts it (`SERVER_RUN`); `sysinit` fills in the rest
//! between the two, through objects it asks `init` for (`res`). Drivers call it for their
//! devices (`MAP_PCI`, `PCI_IRQ`, `DMA_ALLOC`, `FRAMEBUFFER`). `init` tells it when a server
//! ended or must start (`SysPage`).
#![no_std]
#![no_main]

extern crate alloc;

mod bring;
mod dtb;
mod guard;
mod hw;
mod pci;
mod res;

use alloc::vec::Vec;
use core::sync::atomic::Ordering;
use core::time::Duration;

use abi::sysinit as si;
use caps::{abs, cap};
use ipc::{Op, Request, Response, Status};
use resource::{Error as ResError, Owner, Slot};
use sel4::CapRights;

use crate::guard::{GuardSide, open_window};
use crate::res::Remote;

libos::entry!(main);

/// A line for the system log, through `init` (`sysinit` has no console).
macro_rules! say {
    ($($t:tt)*) => { $crate::log(&alloc::format!($($t)*)) };
}
pub(crate) use say;

#[derive(Debug)]
#[allow(dead_code)] // read through Debug, in logs
pub enum SpawnError {
    NoSuchProgram,
    TooManyProcesses,
    TooManyArgs,
    Resource(ResError),
    Init(libos::Error),
}

impl From<ResError> for SpawnError {
    fn from(e: ResError) -> Self {
        SpawnError::Resource(e)
    }
}

pub fn kernel(e: sel4::Error) -> SpawnError {
    SpawnError::Resource(caps::err(e))
}

impl SpawnError {
    fn status(&self) -> Status {
        match self {
            SpawnError::NoSuchProgram => Status::NotFound,
            SpawnError::TooManyArgs => Status::TooLarge,
            SpawnError::Resource(ResError::OutOfMemory | ResError::OutOfSlots)
            | SpawnError::TooManyProcesses => Status::NoMemory,
            _ => Status::BadRequest,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Ui,
    Devices,
    Fs,
    Net,
    Nic(u8),
    Blk,
    Usb,
    Dmaguard,
}

impl Kind {
    fn code(self) -> u64 {
        match self {
            Kind::Ui => si::KIND_UI,
            Kind::Devices => si::KIND_DEVICES,
            Kind::Fs => si::KIND_FS,
            Kind::Net => si::KIND_NET,
            Kind::Nic(i) => si::KIND_NIC | (i as u64) << 8,
            Kind::Blk => si::KIND_BLK,
            Kind::Usb => si::KIND_USB,
            Kind::Dmaguard => si::KIND_DMAGUARD,
        }
    }
}

/// A server `sysinit` made, while it runs.
pub struct Process {
    pub pid: u64,
    pub kind: Kind,
    pub cnode: Slot,
    pub vspace: Slot,
    pub ep: Slot,
    pub ntfn: Slot,
    /// Where the next `MAP_PCI` BAR goes, and the PCI functions it maps (bus mastering and INTx
    /// are turned off when it ends).
    pub mmio_next: usize,
    pub pci: Vec<usize>,
    /// Its `dmaguard` window, and the pid of the `dmaguard` that opened it.
    pub window: Option<usize>,
    pub window_guard: u64,
    /// `FRAMEBUFFER` (`ui`): its pieces. `DMA_ALLOC`: its region (`sysinit`'s, freed only once
    /// the device can no longer reach it).
    pub display: Vec<Slot>,
    pub dma: Vec<Slot>,
}

impl Process {
    pub fn name(&self) -> &'static str {
        match self.kind {
            Kind::Ui => "ui",
            Kind::Devices => "devices",
            Kind::Fs => "fs",
            Kind::Net => "net",
            Kind::Nic(_) => "nic",
            Kind::Blk => "blk",
            Kind::Usb => "usb",
            Kind::Dmaguard => "dmaguard",
        }
    }
}

/// A server being filled in, between `SERVER_NEW` and `SERVER_RUN`.
pub struct Built {
    pub index: usize,
    pub cnode: Slot,
    pub vspace: sel4::cap::VSpace,
    pub ep: Slot,
    pub ntfn: Slot,
}

pub const S: usize = abi::SERVER_CNODE_BITS;

/// Slot `slot` of a server's CNode (`cnode` its slot in `sysinit`).
pub fn slot_in(cnode: Slot, bits: usize, slot: usize) -> sel4::AbsoluteCPtr {
    cap::<sel4::cap_type::CNode>(cnode).absolute_cptr_from_bits_with_depth(slot as u64, bits)
}

impl Built {
    pub fn slot(&self, slot: usize) -> sel4::AbsoluteCPtr {
        slot_in(self.cnode, S, slot)
    }

    /// A badged copy of endpoint or notification `src` at `slot` (Write and GrantReply).
    pub fn mint(&self, slot: usize, src: Slot, badge: u64) -> Result<(), SpawnError> {
        let rights = CapRights::new(true, false, false, true);
        self.slot(slot)
            .mint(&abs(src), rights, badge)
            .map_err(kernel)
    }

    pub fn copy(&self, slot: usize, src: Slot) -> Result<(), SpawnError> {
        self.slot(slot)
            .copy(&abs(src), CapRights::all())
            .map_err(kernel)
    }
}

/// A send-only copy of notification `ntfn` at `dst`, badged `NOTIFY_BADGE | bits`.
pub fn send_only(dst: sel4::AbsoluteCPtr, ntfn: Slot, bits: u64) -> Result<(), SpawnError> {
    Ok(caps::send_only(dst, ntfn, abi::NOTIFY_BADGE | bits)?)
}

/// Slot `slot` of server CNode `cnode` replaced by a send cap to `ntfn` (`send_only`).
pub fn give_send(cnode: Slot, slot: usize, ntfn: Slot, bits: u64) -> Result<(), SpawnError> {
    let dst = slot_in(cnode, S, slot);
    let _ = dst.delete();
    send_only(dst, ntfn, bits)
}

/// The same in a new slot of `sysinit`'s own.
pub fn send_cap(r: &mut Remote, ntfn: Slot, bits: u64) -> Result<Slot, SpawnError> {
    use caps::Alloc;
    let send = r.alloc_copy(res::ROOT)?;
    send_only(abs(send), ntfn, bits)?;
    Ok(send)
}

pub fn owner_of(index: usize) -> Owner {
    index as Owner
}

pub fn my_vspace() -> sel4::cap::VSpace {
    cap(si::CAP_VSPACE as Slot)
}

pub fn log(line: &str) {
    let n = line.len().min(abi::PAGE);
    // SAFETY: the init session page, mapped at SHM_INIT; `n` bounded by it.
    unsafe { core::ptr::copy_nonoverlapping(line.as_ptr(), abi::SHM_INIT as *mut u8, n) };
    let _ = init().control(abi::init::LOG, n as u64);
}

fn init() -> libos::Handle {
    libos::Handle::from_slot(abi::CAP_INIT)
}

pub fn page() -> &'static abi::SysPage {
    // SAFETY: init maps the SysPage there before starting sysinit; all atomics.
    unsafe { &*(si::PAGE_AT as *const abi::SysPage) }
}

/// The notification bound to this thread (PCI lines, `dmaguard`'s reports, `init`'s events).
pub const NTFN: Slot = abi::CAP_NOTIFICATION as Slot;

/// What `sysinit` keeps.
pub struct Sys {
    pub procs: Vec<Option<Process>>,
    pub hw: hw::Hw,
    pub ui: Option<usize>,
    pub devices: Option<usize>,
    pub fs: Option<usize>,
    pub net: Option<usize>,
    pub blk: Option<usize>,
    pub usb: Option<usize>,
    pub nics: [Option<usize>; abi::nic::MAX],
    pub guard: guard::GuardState,
    pub pci: pci::PciState,
    pub kept: bring::Kept,
    /// The `/sbin/net` image is at `init`: `net` may start.
    pub net_image: bool,
    /// Test builds: the victim page of `dmatest` and its checksum.
    pub dma_victim: Option<(Slot, u64)>,
    /// When each kind started lately (`start`'s loop guard).
    pub starts: alloc::collections::BTreeMap<u64, Vec<Duration>>,
}

impl Sys {
    /// Asks `init` for server `kind` with `strings` and fills it in with `extra`: given a
    /// `dmaguard` window of `class` when asked and one is free (`None`: the device is driven
    /// directly). The caller wires it to its peers, then starts it (`run`).
    pub fn create(
        &mut self,
        kind: Kind,
        strings: &[&str],
        class: Option<u64>,
        extra: impl FnOnce(&mut Remote, &mut Built, Option<GuardSide>) -> Result<(), SpawnError>,
    ) -> Result<usize, SpawnError> {
        let side = class.and(self.free_window());
        // Drivers and dmaguard skip the cache operations on coherent DMA (ADR-58).
        let dma = (self.hw.dma_skip && (side.is_some() || kind == Kind::Dmaguard))
            .then_some(libos::dma::COHERENT_ARG);
        let mut len = 0;
        let shm = abi::SHM_INIT as *mut u8;
        for a in strings.iter().copied().chain(dma) {
            if len + a.len() + 1 > abi::PAGE {
                return Err(SpawnError::TooManyArgs);
            }
            // SAFETY: the init session page, mapped at SHM_INIT; within it (checked).
            unsafe {
                core::ptr::copy_nonoverlapping(a.as_ptr(), shm.add(len), a.len());
                shm.add(len + a.len()).write(0);
            }
            len += a.len() + 1;
        }
        let reply = init()
            .call(
                ipc::Op::Control,
                abi::init::SERVER_NEW,
                kind.code(),
                len as u64,
            )
            .map_err(SpawnError::Init)?;
        let (index, pid) = ((reply & 0xffff) as usize, reply >> 16);
        let at = si::child(index);
        let mut b = Built {
            index,
            cnode: (at + si::CHILD_CNODE) as Slot,
            vspace: cap((at + si::CHILD_VSPACE) as Slot),
            ep: (at + si::CHILD_EP) as Slot,
            ntfn: (at + si::CHILD_NTFN) as Slot,
        };
        if self.procs.len() <= index {
            self.procs.resize_with(index + 1, || None);
        }
        self.procs[index] = Some(Process {
            pid,
            kind,
            cnode: b.cnode,
            vspace: (at + si::CHILD_VSPACE) as Slot,
            ep: b.ep,
            ntfn: b.ntfn,
            mmio_next: abi::MMIO,
            pci: Vec::new(),
            window: None,
            window_guard: 0,
            display: Vec::new(),
            dma: Vec::new(),
        });
        let filled = res::with(|r| -> Result<(), SpawnError> {
            b.copy(abi::CAP_NOTIFICATION, b.ntfn)?;
            // Drivers' handle to sysinit.
            b.mint(
                abi::CAP_SYSINIT,
                si::CAP_SELF_EP as Slot,
                ipc::badge(index as u64, 0),
            )?;
            if let (Some(class), Some(g)) = (class, side) {
                open_window(r, &b, g, class)?;
            }
            extra(r, &mut b, side)
        });
        if let Err(e) = filled {
            // Gone without counting as a crash (no restart for it); a window it opened too.
            let _ = init().control(abi::init::SERVER_DROP, index as u64);
            for w in 0..abi::dmaguard::DRIVERS {
                let t = &guard::guard_table().windows[w];
                if t.client.load(Ordering::Acquire) == index as u64 + 1 {
                    self.drop_window(w, 0);
                }
            }
            self.procs[index] = None;
            res::with(|r| r.end_owner(owner_of(index)));
            return Err(e);
        }
        self.set_window(index, side);
        Ok(index)
    }

    /// Starts server `index` (`SERVER_RUN`), once its peers' caps are in place: a server that
    /// ran first could signal an empty peer slot and wait for good (chaos 8 run 2: `fs` posted
    /// a request before it had the new `blk`'s cap; `blk` never heard of it).
    pub fn run(&mut self, index: usize) -> Result<(), SpawnError> {
        init()
            .call(ipc::Op::Control, abi::init::SERVER_RUN, index as u64, 0)
            .map(drop)
            .map_err(SpawnError::Init)
    }

    /// Server `index` ended (`init` freed it): what was its goes, and `init`'s
    /// service order says whether it starts again (`EVENT_START`).
    fn ended(&mut self, index: usize) {
        let Some(p) = self.procs.get_mut(index).and_then(Option::take) else {
            return;
        };
        // Its window first (dmaguard may tidy up through it: NVMe's queues deleted), then its
        // devices stop DMA and interrupts, then its DMA memory is freed.
        if let Some(w) = p.window {
            self.drop_window(w, p.window_guard);
        }
        for &bdf in &p.pci {
            let _ = self.pci_command(bdf, pci::INTX_DISABLE, pci::BUS_MASTER);
        }
        self.pci_ended(index, p.kind);
        res::with(|r| {
            for &s in p.dma.iter().chain(&p.display) {
                let _ = r.free_object(s);
            }
            r.end_owner(owner_of(index));
        });
        let singles = [
            &mut self.ui,
            &mut self.devices,
            &mut self.fs,
            &mut self.net,
            &mut self.blk,
            &mut self.usb,
        ];
        for s in singles.into_iter().chain(self.nics.iter_mut()) {
            if *s == Some(index) {
                *s = None;
            }
        }
        if p.kind == Kind::Dmaguard {
            self.guard_ended();
        }
    }

    /// `init`'s events (`SysPage`).
    pub fn events(&mut self) {
        let pg = page();
        loop {
            let tail = pg.tail.load(Ordering::Relaxed);
            if tail == pg.head.load(Ordering::Acquire) {
                return;
            }
            let e = &pg.events[tail as usize % si::EVENTS];
            let (kind, index) = (
                e.kind.load(Ordering::Relaxed),
                e.index.load(Ordering::Relaxed) as usize,
            );
            pg.tail.store(tail.wrapping_add(1), Ordering::Release);
            match kind {
                si::EVENT_ENDED => self.ended(index),
                si::EVENT_START => self.start(index as u64),
                si::EVENT_DMA_TEST => self.dma_test(index as u64),
                si::EVENT_DMA_CHECK => self.dma_check(),
                si::EVENT_NET_IMAGE => {
                    self.net_image = true;
                    if self.net.is_none() {
                        self.start(si::KIND_NET);
                    }
                }
                _ => {}
            }
        }
    }

    /// Starts (again) the server of kind `code` (`si::KIND_*`).
    fn start(&mut self, code: u64) {
        // Asked twice (init's own rule and svcmgr both): one runs already.
        let running = match code & 0xff {
            si::KIND_UI => self.ui.is_some(),
            si::KIND_DEVICES => self.devices.is_some(),
            si::KIND_FS => self.fs.is_some(),
            si::KIND_NET => self.net.is_some(),
            si::KIND_NIC => self
                .nics
                .get((code >> 8 & 0xff) as usize)
                .is_some_and(Option::is_some),
            si::KIND_BLK => self.blk.is_some(),
            si::KIND_USB => self.usb.is_some(),
            si::KIND_DMAGUARD => self.guard.guard.is_some(),
            _ => false,
        };
        if running {
            return;
        }
        // More than 10 starts of one kind in 10 s: a loop, not a recovery. It stays down.
        let now = libos::now();
        let starts = self.starts.entry(code).or_default();
        starts.retain(|&t| now - t < Duration::from_secs(10));
        starts.push(now);
        if starts.len() > 10 {
            say!("server {code:#x} started 10 times in 10 s; not again");
            return;
        }
        let result = match code & 0xff {
            si::KIND_UI => self.start_ui(),
            si::KIND_DEVICES => self.start_devices(),
            si::KIND_FS => self.start_fs(),
            si::KIND_NET if self.net_image => self.start_net(),
            si::KIND_NIC => self.start_nic((code >> 8 & 0xff) as usize),
            si::KIND_BLK => self.start_blk(),
            si::KIND_USB => self.start_usb(),
            si::KIND_DMAGUARD => self.start_dmaguard(),
            _ => Ok(()),
        };
        if let Err(e) = result {
            say!("cannot start server {code:#x}: {e:?}");
        }
    }

    /// A driver's request.
    fn request(&mut self, index: usize, req: Request) -> Response {
        let Some(p) = self.procs.get(index).and_then(Option::as_ref) else {
            return Response::err(Status::NotPermitted);
        };
        let kind = p.kind;
        let answer = |r: Result<u64, SpawnError>| match r {
            Ok(v) => Response::ok(v),
            Err(e) => Response::err(e.status()),
        };
        match req.handle {
            abi::init::MAP_PCI => answer(self.map_pci(index, req.offset).map(|v| v as u64)),
            abi::init::PCI_IRQ => answer(self.pci_irq(index, req.offset).map(|()| 0)),
            abi::init::DMA_ALLOC => answer(self.dma_alloc(index, req.offset)),
            abi::init::FRAMEBUFFER if kind == Kind::Ui => {
                answer(self.framebuffer(index, req.offset as usize))
            }
            _ => Response::err(Status::BadRequest),
        }
    }

    fn notified(&mut self, bits: u64) {
        self.pci_notified(bits);
        if bits & abi::dmaguard::NOTIFY_REPORT != 0 {
            self.guard_reports();
        }
        if bits & si::NOTIFY_EVENTS != 0 {
            self.events();
        }
    }
}

fn main(args: libos::Args) -> i64 {
    // SAFETY: init maps this thread's IPC buffer there; the sel4 crate's calls use it.
    sel4::set_ipc_buffer(unsafe { &mut *(abi::IPC_BUFFER as *mut sel4::IpcBuffer) });
    caps::set_cnode(si::CAP_CNODE as Slot);
    res::init();
    let mut sys = Sys {
        procs: Vec::new(),
        hw: hw::Hw::from_args(&args),
        ui: None,
        devices: None,
        fs: None,
        net: None,
        blk: None,
        usb: None,
        nics: [None; abi::nic::MAX],
        guard: guard::GuardState::default(),
        pci: pci::PciState::default(),
        kept: bring::Kept::default(),
        net_image: false,
        dma_victim: None,
        starts: alloc::collections::BTreeMap::new(),
    };
    if sys.hw.dma_skip {
        say!("dma: PCIe is dma-coherent, cache operations skipped");
    }
    if let Err(e) = sys.start_servers() {
        say!("system servers: {e:?}");
    }
    let ep = cap::<sel4::cap_type::Endpoint>(abi::CAP_SERVE as Slot);
    let reply = cap::<sel4::cap_type::Reply>(abi::CAP_REPLY_FIRST as Slot);
    loop {
        let (info, badge) = ep.recv(reply);
        if badge & abi::NOTIFY_BADGE != 0 {
            sys.notified(badge & !abi::NOTIFY_BADGE);
            continue;
        }
        let words = sel4::with_ipc_buffer(|b| {
            let m = b.msg_regs();
            [m[0], m[1], m[2]]
        });
        let response = match Request::decode(info.label(), words)
            .filter(|_| info.length() >= ipc::REQUEST_WORDS)
        {
            Some(req) if req.op == Op::Control => {
                sys.request(ipc::badge_client(badge) as usize, req)
            }
            _ => Response::err(Status::BadRequest),
        };
        let (label, [value]) = response.encode();
        reply.send_with_mrs(sel4::MessageInfo::new(label, 0, 0, 1), [value]);
    }
}
