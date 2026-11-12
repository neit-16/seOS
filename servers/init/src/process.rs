//! Process manager: starts programs from the ELF images built into `init`, connects them to the
//! system services, serves `init`'s own requests (handle protocol, `abi::init`), handles faults,
//! and frees everything a process held when it ends.
//!
//! Every object of a process (and every cap copy made for it) is charged to its own allocator
//! owner, so `free_owner` is the whole cleanup: no per-cap bookkeeping, no RAII. A session is a
//! badged endpoint cap in the client's CNode plus a region shared with the server; the region's
//! frames belong to the client, so they disappear from the server when the client ends.

use abi::PAGE;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;
use ipc::{Op, Request, Response, Status};
use resource::{Allocator, Error as ResError, Owner, Slot};
use sel4::init_thread::slot::{ASID_POOL, IRQ_CONTROL, SMC, TCB, VSPACE};
use sel4::{CapRights, FrameObjectType, ObjectBlueprint, TranslationTableObjectType};

use crate::kernel::{Sel4, abs, cap, code, cptr};
use crate::res::{self, ROOT};
use crate::vspace::{self, Rights};

pub type Pid = u64;

/// The system servers: all `init` embeds. Programs come from the disk (`/bin`).
static UI: &[u8] = include_bytes!(env!("UI_ELF"));
static DEVICES: &[u8] = include_bytes!(env!("DEVICES_ELF"));
static FS: &[u8] = include_bytes!(env!("FS_ELF"));
/// Test builds: the sample programs (ADR-11) for the process self-tests, which run before
/// any disk access.
#[cfg(feature = "selftest")]
static DEMO: &[u8] = include_bytes!(env!("DEMO_ELF"));
#[cfg(feature = "selftest")]
const PROGRAMS: &[&str] = &[
    "hello",
    "exit",
    "counter",
    "spin",
    "crash",
    "wx",
    "hog",
    "keep",
    "peek",
    "pause",
    "ipc-server",
    "ipc-client",
    "greet",
    "typing",
    "parent",
];

/// Owners 0 and 1 are `ROOT` and `TEST`; each process gets one of the rest.
const FIRST_OWNER: usize = 2;
const MAX_PROCESSES: usize = resource::MAX_OWNERS - FIRST_OWNER;
/// RAM pool of each program.
pub const PROCESS_LIMIT: u64 = 16 << 20;
/// RAM pool of each system server: their whole budget, fixed at start.
const SERVER_LIMIT: u64 = 2 << 20;
/// `fs` also holds the 2 MiB DMA region its block cache lives in (4 MB in all).
const FS_LIMIT: u64 = 6 << 20;
/// RAM that programs can never take: kept for the system servers.
pub const SYSTEM_RESERVE: u64 = 8 << 20;
/// Where `init` maps a frame for a moment to fill it.
const SCRATCH: usize = 0x60_0000_0000;
/// `init`'s side of each process's `init` session: one page per process index.
const INIT_SESSIONS: usize = 0x61_0000_0000;
/// `init`'s mapping of the page it shares with `ui`.
const INIT_UI_PAGE: usize = 0x62_0000_0000;
/// `init`'s mapping of the page it shares with `fs` (clients that ended).
const INIT_FS_PAGE: usize = 0x62_0000_1000;
/// `init`'s view of a caller's `EXEC` buffer while it builds a process from it.
const INIT_EXEC: usize = 0x64_0000_0000;
/// `fs` is started again after a crash at most this many times.
const FS_RESTARTS: u32 = 5;
/// Exit codes kept for a later `wait`.
const EXITED_KEPT: usize = 64;

/// Fixed priorities (ADR-14): `init` 255, then `ui`, `devices`, then programs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    Focus = 60,
    #[cfg(feature = "selftest")]
    Background = 50,
}
const PRIO_UI: u8 = 200;
const PRIO_DEVICES: u8 = 190;
const PRIO_FS: u8 = 185;

#[derive(Debug)]
#[allow(dead_code)] // fields are read through Debug, in logs
pub enum SpawnError {
    NoSuchProgram,
    /// No free process slot or hardware ASID (at most 255 address spaces, ADR-17).
    TooManyProcesses,
    BadElf(elf::Error),
    /// A page would be both writable and executable (W^X).
    WriteExecute,
    TooManyArgs,
    Resource(ResError),
}

impl From<ResError> for SpawnError {
    fn from(e: ResError) -> Self {
        SpawnError::Resource(e)
    }
}

impl SpawnError {
    fn status(&self) -> Status {
        match self {
            SpawnError::NoSuchProgram => Status::NotFound,
            SpawnError::TooManyArgs => Status::TooLarge,
            SpawnError::Resource(ResError::OutOfMemory) | SpawnError::TooManyProcesses => {
                Status::NoMemory
            }
            _ => Status::BadRequest,
        }
    }
}

#[cfg(feature = "selftest")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Code(i64),
    /// Killed by `init` after a fault.
    Fault,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Program,
    Ui,
    Devices,
    Fs,
}

struct Process {
    pid: Pid,
    kind: Kind,
    name: [u8; 16],
    tcb: Slot,
    vspace: Slot,
    /// The process's own endpoint (`CAP_SERVE`): where its clients send.
    ep: Slot,
    cnode: Slot,
    /// Servers: the notification bound to the thread.
    ntfn: Option<Slot>,
    /// Servers: where the next `MAP_PCI` BAR goes.
    mmio_next: usize,
    /// Programs: the frames of their `fs` session, to share again with a restarted `fs`.
    fs_frames: Vec<Slot>,
    /// The frames of its `EXEC` buffer (`EXEC_BUFFER`), freed by the next `SPAWN`.
    exec_frames: Vec<Slot>,
    /// Top of the heap (`GROW`).
    brk: usize,
    priority: u8,
    parent: Option<usize>,
    /// The shell `init` started: restarted when it ends, never ended by Ctrl+C.
    leader: bool,
}

impl Process {
    fn name(&self) -> &str {
        let len = self.name.iter().position(|&b| b == 0).unwrap_or(16);
        core::str::from_utf8(&self.name[..len]).unwrap_or("?")
    }
}

/// A process blocked in `WAIT`: its saved reply cap.
struct Waiter {
    target: Pid,
    caller: usize,
    reply: Slot,
}

pub struct Processes {
    ep: Slot,
    /// On the heap: `init`'s stack has no guard page, and the table is about 30 KB.
    procs: Vec<Option<Process>>,
    next_pid: Pid,
    ui: Option<usize>,
    devices: Option<usize>,
    fs: Option<usize>,
    /// The ECAM pages of bus 0 (one per function), for reading BARs in `MAP_PCI`.
    ecam: Vec<Slot>,
    /// IRQ handler caps of the four PCIe INTx lines, and which process holds each (`PCI_IRQ`).
    pci_irqs: [Option<Slot>; 4],
    pci_irq_holder: [Option<usize>; 4],
    pci_irq_base: usize,
    /// The page shared with `fs`, and the send cap to its notification (`NOTIFY_CLIENTS`).
    fs_page: Option<Slot>,
    fs_signal: Option<Slot>,
    /// Send cap to `fs`'s notification with `NOTIFY_POWER` (the power button).
    fs_power: Option<Slot>,
    fs_restarts: u32,
    /// The shell's image, from `fs` (`SHELL_IMAGE`); kept to start the shell again.
    shell_image: Option<Vec<u8>>,
    /// Send cap to `ui`'s notification (`NOTIFY_LOG`).
    ui_signal: Option<Slot>,
    foreground: Option<usize>,
    exited: Vec<(Pid, i64)>,
    waiters: Vec<Waiter>,
    /// RAM at boot, for `MEMINFO`.
    total_ram: u64,
    /// Arguments for the shell when (re)started.
    shell_args: &'static [&'static str],
}

fn owner_of(index: usize) -> Owner {
    (FIRST_OWNER + index) as Owner
}

fn kernel(e: sel4::Error) -> SpawnError {
    SpawnError::Resource(ResError::Kernel(code(e)))
}

impl Processes {
    pub fn new(total_ram: u64) -> Self {
        let ep = res::with(|r| r.alloc(ROOT, ObjectBlueprint::Endpoint)).expect("init endpoint");
        Processes {
            ep,
            procs: (0..MAX_PROCESSES).map(|_| None).collect(),
            next_pid: 1,
            ui: None,
            devices: None,
            fs: None,
            ecam: Vec::new(),
            pci_irqs: [None; 4],
            pci_irq_holder: [None; 4],
            pci_irq_base: 0,
            fs_page: None,
            fs_signal: None,
            fs_power: None,
            fs_restarts: 0,
            shell_image: None,
            ui_signal: None,
            foreground: None,
            exited: Vec::new(),
            waiters: Vec::new(),
            total_ram,
            shell_args: &[],
        }
    }

    /// Starts the shell with the console's input; `init` restarts it whenever it ends.
    /// Serves requests until `fs` has sent the shell's image (it does so once it has mounted
    /// the disk).
    pub fn wait_shell_image(&mut self) {
        if self.shell_image.is_none() {
            log::info!("waiting for fs to load /bin/shell");
        }
        while self.shell_image.is_none() {
            self.handle_next();
        }
    }

    /// The shell comes from the disk: `fs` sends its image after mounting.
    pub fn start_shell(&mut self, args: &'static [&'static str]) -> Result<Pid, SpawnError> {
        self.shell_args = args;
        self.wait_shell_image();
        let image = self.shell_image.take().unwrap();
        let mut strings = alloc::vec!["shell"];
        strings.extend_from_slice(args);
        let started = self.spawn_child(
            &image,
            "shell",
            &strings,
            None,
            Priority::Focus as u8,
            None,
            true,
        );
        self.shell_image = Some(image);
        let pid = started?;
        let index = self.find(pid).expect("just started");
        if let Some(p) = self.procs[index].as_mut() {
            p.leader = true;
        }
        Ok(pid)
    }

    /// Programs alive (system servers not counted).
    #[cfg(feature = "selftest")]
    pub fn alive(&self) -> usize {
        self.procs
            .iter()
            .flatten()
            .filter(|p| p.kind == Kind::Program)
            .count()
    }

    /// Starts `ui` (console: takes the PL011 and its interrupt, and `init`'s log output) and
    /// `devices` (time: RTC + the kernel's shared timer).
    pub fn start_servers(&mut self, dtb: &fdt::Fdt) -> Result<(), SpawnError> {
        let pl011 = crate::dtb::device(dtb, "arm,pl011");
        let mut signal = None;
        let quirk = crate::dtb::has_property(dtb, "arm,pl011", "os,imsc-inverted");
        let ui_args: &[&str] = if quirk { &["imsc-inverted"] } else { &[] };
        let ui_strings: Vec<&str> = core::iter::once("ui")
            .chain(ui_args.iter().copied())
            .collect();
        let ui = self.create(Kind::Ui, UI, "ui", &ui_strings, PRIO_UI, None, |r, p| {
            let owner = owner_of(p.index);
            // The page shared with init (log ring and foreground) belongs to init.
            let page = r.alloc(ROOT, FrameObjectType::GRANULE.blueprint())?;
            vspace::map(r, ROOT, VSPACE.cap(), page, INIT_UI_PAGE, Rights::RW)?;
            let copy = r.alloc_copy(owner)?;
            abs(copy)
                .copy(&abs(page), CapRights::all())
                .map_err(kernel)?;
            vspace::map(r, owner, p.vspace, copy, abi::UI_PAGE, Rights::RW)?;
            // SAFETY: just mapped, zeroed by the kernel; only init and ui use it, atomically.
            let ui_page = unsafe { &*(INIT_UI_PAGE as *const abi::UiPage) };
            ui_page.foreground.store(u32::MAX, Ordering::Release);
            let ntfn = bind_notification(r, owner, p)?;
            let send = r.alloc_copy(ROOT)?;
            let log_badge = abi::NOTIFY_BADGE | abi::NOTIFY_LOG;
            abs(send)
                .mint(&abs(ntfn), CapRights::write_only(), log_badge)
                .map_err(kernel)?;
            signal = Some(send);
            {
                let dev = pl011.as_ref().ok_or(SpawnError::NoSuchProgram)?;
                let spi = dev.irq.ok_or(SpawnError::NoSuchProgram)?;
                // The frame init printed through so far; init keeps it for panics only.
                let frame = r.alloc_copy(owner)?;
                abs(frame)
                    .copy(&abs(crate::console::uart_frame()), CapRights::all())
                    .map_err(kernel)?;
                vspace::map(r, owner, p.vspace, frame, abi::UART, Rights::Device)?;
                let irq = r.alloc_copy(owner)?;
                IRQ_CONTROL
                    .cap()
                    .irq_control_get_trigger(spi as _, false, &abs(irq))
                    .map_err(kernel)?;
                let irq_ntfn = r.alloc_copy(owner)?;
                let irq_badge = abi::NOTIFY_BADGE | abi::NOTIFY_IRQ;
                abs(irq_ntfn)
                    .mint(&abs(ntfn), CapRights::write_only(), irq_badge)
                    .map_err(kernel)?;
                cap::<sel4::cap_type::IrqHandler>(irq)
                    .irq_handler_set_notification(cap(irq_ntfn))
                    .map_err(kernel)?;
                p.copy(abi::CAP_IRQ, irq)?;
            }
            Ok(())
        })?;
        self.ui = Some(ui);
        self.ui_signal = signal;
        if let Some(signal) = signal {
            crate::console::hand_over(INIT_UI_PAGE, signal);
        }

        let rtc = crate::dtb::device(dtb, "arm,pl031").ok_or(SpawnError::NoSuchProgram)?;
        let gpio = crate::dtb::device(dtb, "arm,pl061");
        let power = crate::dtb::power_button_pin(dtb).filter(|_| gpio.is_some());
        let power_arg = power.map(|pin| alloc::format!("power={pin}"));
        let pcie = crate::dtb::pcie(dtb);
        let pci_args = pcie.as_ref().map(|p| {
            [
                alloc::format!("pci-mmio={:#x}:{:#x}", p.mmio, p.mmio_len),
                alloc::format!("pci-irq={}", p.irq),
            ]
        });
        let dev_args: Vec<&str> = power_arg
            .iter()
            .chain(pci_args.iter().flatten())
            .map(|a| a.as_str())
            .collect();
        let mut ecam = Vec::new();
        let mut pci_irqs = [None; 4];
        let dev_strings: Vec<&str> = core::iter::once("devices")
            .chain(dev_args.iter().copied())
            .collect();
        let devices = self.create(
            Kind::Devices,
            DEVICES,
            "devices",
            &dev_strings,
            PRIO_DEVICES,
            None,
            |r, p| {
                let owner = owner_of(p.index);
                let device = FrameObjectType::GRANULE.blueprint();
                let frame = r.alloc_device(owner, device, rtc.paddr)?;
                vspace::map(r, owner, p.vspace, frame, abi::RTC, Rights::Device)?;
                let ntfn = bind_notification(r, owner, p)?;
                p.mint(
                    abi::CAP_NOTIFICATION,
                    ntfn,
                    abi::NOTIFY_BADGE | abi::NOTIFY_TIMER,
                )?;
                if let (Some(gpio), Some(_)) = (&gpio, power) {
                    let spi = gpio.irq.ok_or(SpawnError::NoSuchProgram)?;
                    let frame = r.alloc_device(owner, device, gpio.paddr)?;
                    vspace::map(r, owner, p.vspace, frame, abi::GPIO, Rights::Device)?;
                    let irq = r.alloc_copy(owner)?;
                    IRQ_CONTROL
                        .cap()
                        .irq_control_get_trigger(spi as _, false, &abs(irq))
                        .map_err(kernel)?;
                    let irq_ntfn = r.alloc_copy(owner)?;
                    let irq_badge = abi::NOTIFY_BADGE | abi::NOTIFY_IRQ;
                    abs(irq_ntfn)
                        .mint(&abs(ntfn), CapRights::write_only(), irq_badge)
                        .map_err(kernel)?;
                    cap::<sel4::cap_type::IrqHandler>(irq)
                        .irq_handler_set_notification(cap(irq_ntfn))
                        .map_err(kernel)?;
                    p.copy(abi::CAP_IRQ, irq)?;
                }
                if let Some(pcie) = &pcie {
                    // Bus 0 of the ECAM: the only bus with devices on both targets.
                    for off in (0..abi::ECAM_SIZE).step_by(abi::PAGE) {
                        let frame = r.alloc_device(owner, device, pcie.ecam + off as u64)?;
                        vspace::map(r, owner, p.vspace, frame, abi::ECAM + off, Rights::Device)?;
                        ecam.push(frame);
                    }
                    // Handler caps for the four INTx lines, while init still holds IRQControl;
                    // `PCI_IRQ` hands them to drivers.
                    for (i, slot) in pci_irqs.iter_mut().enumerate() {
                        let irq = r.alloc_copy(ROOT)?;
                        IRQ_CONTROL
                            .cap()
                            .irq_control_get_trigger((pcie.irq + i) as _, false, &abs(irq))
                            .map_err(kernel)?;
                        *slot = Some(irq);
                    }
                }
                // IRQControl and the SMC cap: devices becomes their only holder (IRQControl cannot be
                // copied; devices registers the shared-timer wake-ups and powers the machine off).
                p.slot(abi::CAP_IRQ_CONTROL)
                    .move_(&abs(IRQ_CONTROL.cptr().bits() as Slot))
                    .map_err(kernel)?;
                p.slot(abi::CAP_SMC)
                    .move_(&abs(SMC.cptr().bits() as Slot))
                    .map_err(kernel)?;
                Ok(())
            },
        )?;
        self.devices = Some(devices);
        self.ecam = ecam;
        self.pci_irqs = pci_irqs;
        self.pci_irq_base = pcie.as_ref().map_or(0, |p| p.irq);

        self.start_fs()
    }

    /// Starts `fs` (the disk): it prints through `ui`, reads the time from `devices`,
    /// and waits on its own notification while disk commands are in flight. `devices` gets a
    /// send cap to that notification for `ALARM`, and `init` one for `NOTIFY_CLIENTS`.
    fn start_fs(&mut self) -> Result<(), SpawnError> {
        let (ui, devices) = (
            self.ui.ok_or(SpawnError::NoSuchProgram)?,
            self.devices.ok_or(SpawnError::NoSuchProgram)?,
        );
        let (ui_ep, ui_vspace) = self.procs[ui].as_ref().map(|p| (p.ep, p.vspace)).unwrap();
        let (devices_ep, devices_cnode) = self.procs[devices]
            .as_ref()
            .map(|p| (p.ep, p.cnode))
            .unwrap();
        let page = match self.fs_page {
            Some(page) => page,
            None => {
                let page = res::with(|r| -> Result<Slot, SpawnError> {
                    let page = r.alloc(ROOT, FrameObjectType::GRANULE.blueprint())?;
                    vspace::map(r, ROOT, VSPACE.cap(), page, INIT_FS_PAGE, Rights::RW)?;
                    Ok(page)
                })?;
                self.fs_page = Some(page);
                page
            }
        };
        if let Some(old) = self.fs_signal.take() {
            // Its notification died with the old fs; the slot is already empty.
            let _ = res::delete(old);
        }
        let fs_args: &[&str] = if cfg!(feature = "selftest") {
            &["--selftest"]
        } else {
            &[]
        };
        if let Some(old) = self.fs_power.take() {
            let _ = res::delete(old);
        }
        let (mut signal, mut power) = (None, None);
        let fs_strings: Vec<&str> = core::iter::once("fs")
            .chain(fs_args.iter().copied())
            .collect();
        let fs = self.create(Kind::Fs, FS, "fs", &fs_strings, PRIO_FS, None, |r, p| {
            let owner = owner_of(p.index);
            console(r, p, ui, ui_ep, ui_vspace)?;
            p.mint(abi::CAP_DEVICES, devices_ep, ipc::badge(p.index as u64, 0))?;
            let ntfn = bind_notification(r, owner, p)?;
            p.copy(abi::CAP_NOTIFICATION, ntfn)?;
            let copy = r.alloc_copy(owner)?;
            abs(copy)
                .copy(&abs(page), CapRights::all())
                .map_err(kernel)?;
            vspace::map(r, owner, p.vspace, copy, abi::FS_PAGE, Rights::RW)?;
            let send = r.alloc_copy(ROOT)?;
            abs(send)
                .mint(
                    &abs(ntfn),
                    CapRights::write_only(),
                    abi::NOTIFY_BADGE | abi::NOTIFY_CLIENTS,
                )
                .map_err(kernel)?;
            signal = Some(send);
            let send = r.alloc_copy(ROOT)?;
            abs(send)
                .mint(
                    &abs(ntfn),
                    CapRights::write_only(),
                    abi::NOTIFY_BADGE | abi::NOTIFY_POWER,
                )
                .map_err(kernel)?;
            power = Some(send);
            let alarm = slot_in(devices_cnode, abi::CAP_ALARM);
            let _ = alarm.delete();
            alarm
                .mint(
                    &abs(ntfn),
                    CapRights::write_only(),
                    abi::NOTIFY_BADGE | abi::NOTIFY_TIMER,
                )
                .map_err(kernel)
        })?;
        self.fs = Some(fs);
        self.fs_signal = signal;
        self.fs_power = power;
        Ok(())
    }

    /// After `fs` was started again: every running program gets a handle to the new `fs`, and
    /// its session frames are shared with it.
    fn reconnect_fs(&mut self) -> Result<(), SpawnError> {
        let fs = self.fs.ok_or(SpawnError::NoSuchProgram)?;
        let (fs_ep, fs_vspace) = self.procs[fs].as_ref().map(|p| (p.ep, p.vspace)).unwrap();
        for (j, p) in self.procs.iter().enumerate() {
            let Some(p) = p.as_ref().filter(|p| p.kind == Kind::Program) else {
                continue;
            };
            let slot = slot_in(p.cnode, abi::CAP_FS);
            let _ = slot.delete();
            slot.mint(
                &abs(fs_ep),
                CapRights::new(true, false, false, true),
                ipc::badge(j as u64, 0),
            )
            .map_err(kernel)?;
            let at = abi::SESSIONS + j * abi::SESSION_STRIDE;
            res::with(|r| -> Result<(), SpawnError> {
                for (k, &frame) in p.fs_frames.iter().enumerate() {
                    let copy = r.alloc_copy(owner_of(j))?;
                    abs(copy)
                        .copy(&abs(frame), CapRights::all())
                        .map_err(kernel)?;
                    vspace::map(
                        r,
                        owner_of(fs),
                        cap(fs_vspace),
                        copy,
                        at + k * PAGE,
                        Rights::RW,
                    )?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    /// Process `index` called a server that died while handling the call. Without MCS, its
    /// reply cap died with the server, so it would wait forever: make the call return `Closed`
    /// instead (the instruction after `svc`, with that status as the reply's label).
    fn fail_call(&self, index: usize) {
        let Some(p) = self.procs.get(index).and_then(Option::as_ref) else {
            return;
        };
        let tcb = cap::<sel4::cap_type::Tcb>(p.tcb);
        let Ok(mut regs) = tcb.tcb_read_all_registers(false) else {
            return;
        };
        // While blocked in a system call, `pc` is the `svc` instruction (seL4 restarts it).
        *regs.pc_mut() += 4;
        // seL4_MessageInfo: label << 12 | length.
        *regs.gpr_mut(1) = (Status::Closed as u64) << 12 | 1;
        *regs.gpr_mut(2) = 0;
        if tcb.tcb_write_all_registers(true, &mut regs).is_err() {
            log::warn!("pid {}: cannot end its call to a dead server", p.pid);
        }
    }

    /// Tells `fs` that process `index` ended, so it closes that client's handles.
    fn client_ended(&self, index: usize) {
        let bit = 1 << (index % 64);
        if let Some(signal) = self.ui_signal {
            // SAFETY: mapped in start_servers; init and ui only touch it atomically.
            let page = unsafe { &*(INIT_UI_PAGE as *const abi::UiPage) };
            page.ended[index / 64].fetch_or(bit, Ordering::Release);
            cap::<sel4::cap_type::Notification>(signal).signal();
        }
        if let Some(signal) = self.fs_signal {
            // SAFETY: mapped in start_fs; init and fs only touch it atomically.
            let page = unsafe { &*(INIT_FS_PAGE as *const abi::FsPage) };
            page.ended[index / 64].fetch_or(bit, Ordering::Release);
            cap::<sel4::cap_type::Notification>(signal).signal();
        }
    }

    /// Starts program `name` with `args` (after the name), connected to the console, `devices`,
    /// `init`, and optionally to the program `connect` as a server. The only way to create a
    /// process (ADR-11). `Focus` also gives it the console's input.
    #[cfg(feature = "selftest")]
    pub fn spawn(
        &mut self,
        name: &str,
        args: &[&str],
        connect: Option<Pid>,
        priority: Priority,
    ) -> Result<Pid, SpawnError> {
        if !PROGRAMS.contains(&name) {
            return Err(SpawnError::NoSuchProgram);
        }
        let strings: Vec<&str> = core::iter::once(name).chain(args.iter().copied()).collect();
        let focus = priority == Priority::Focus;
        self.spawn_child(DEMO, name, &strings, connect, priority as u8, None, focus)
    }

    /// Starts a program from `image`; `strings` become its `ARGS` page (argv[0] first), `name`
    /// its name in `ps`. `focus`: it gets the console's input.
    #[allow(clippy::too_many_arguments)]
    fn spawn_child(
        &mut self,
        image: &[u8],
        name: &str,
        strings: &[&str],
        connect: Option<Pid>,
        priority: u8,
        parent: Option<usize>,
        focus: bool,
    ) -> Result<Pid, SpawnError> {
        let connect = match connect {
            Some(pid) => Some(self.find(pid).ok_or(SpawnError::NoSuchProgram)?),
            None => None,
        };
        let servers = [self.ui, self.devices, self.fs, connect]
            .map(|i| i.and_then(|i| self.procs[i].as_ref().map(|p| (i, p.ep, p.vspace))));
        let mut fs_frames = Vec::new();
        let index = self.create(
            Kind::Program,
            image,
            name,
            strings,
            priority,
            parent,
            |r, p| {
                let owner = owner_of(p.index);
                let me = p.index as u64;
                if let Some((ui, ep, vspace)) = servers[0] {
                    console(r, p, ui, ep, vspace)?;
                }
                if let Some((_, ep, _)) = servers[1] {
                    p.mint(abi::CAP_DEVICES, ep, ipc::badge(me, 0))?;
                }
                if let Some((fs, ep, vspace)) = servers[2] {
                    p.mint(abi::CAP_FS, ep, ipc::badge(me, 0))?;
                    let at = abi::SESSIONS + p.index * abi::SESSION_STRIDE;
                    fs_frames = share(
                        r,
                        owner,
                        p.vspace,
                        abi::SHM_FS,
                        owner_of(fs),
                        cap(vspace),
                        at,
                        abi::SHM_FS_SIZE,
                    )?;
                }
                if let Some((server, ep, vspace)) = servers[3] {
                    p.mint(abi::CAP_CONNECT, ep, ipc::badge(me, 0))?;
                    let at = abi::SESSIONS + p.index * abi::SESSION_STRIDE;
                    let size = abi::SHM_CONNECT_SIZE;
                    share(
                        r,
                        owner,
                        p.vspace,
                        abi::SHM_CONNECT,
                        owner_of(server),
                        cap(vspace),
                        at,
                        size,
                    )?;
                }
                Ok(())
            },
        )?;
        self.procs[index].as_mut().unwrap().fs_frames = fs_frames;
        if focus {
            self.set_foreground(Some(index));
        }
        Ok(self.procs[index].as_ref().unwrap().pid)
    }

    /// Builds a process, connects it to `init`, runs `extra` (more caps and mappings), then starts
    /// it. On any error everything allocated for it is freed.
    #[allow(clippy::too_many_arguments)]
    fn create(
        &mut self,
        kind: Kind,
        image: &[u8],
        name: &str,
        strings: &[&str],
        priority: u8,
        parent: Option<usize>,
        extra: impl FnOnce(&mut Allocator<Sel4>, &mut Built) -> Result<(), SpawnError>,
    ) -> Result<usize, SpawnError> {
        let index = self
            .procs
            .iter()
            .position(Option::is_none)
            .ok_or(SpawnError::TooManyProcesses)?;
        let owner = owner_of(index);
        let pid = self.next_pid;
        let limit = match kind {
            Kind::Program => PROCESS_LIMIT,
            Kind::Fs => FS_LIMIT,
            _ => SERVER_LIMIT,
        };
        res::with(|r| r.set_limit(owner, limit));
        let init_ep = self.ep;
        let built = build(owner, index, image, strings, priority).and_then(|mut b| {
            res::with(|r| -> Result<Built, SpawnError> {
                b.mint(abi::CAP_INIT, init_ep, ipc::badge(index as u64, 0))?;
                b.mint(abi::CAP_FAULT, init_ep, abi::FAULT_BADGE | index as u64)?;
                let at = INIT_SESSIONS + index * PAGE;
                share(
                    r,
                    owner,
                    b.vspace,
                    abi::SHM_INIT,
                    ROOT,
                    VSPACE.cap(),
                    at,
                    PAGE,
                )?;
                if kind != Kind::Program {
                    // Servers save reply caps into their own CNode.
                    b.copy(abi::CAP_CNODE, b.cnode)?;
                }
                extra(r, &mut b)?;
                Ok(b)
            })
        });
        let b = match built {
            Ok(b) => b,
            Err(e) => {
                res::with(|r| r.free_owner(owner)).expect("free failed spawn");
                return Err(e);
            }
        };
        cap::<sel4::cap_type::Tcb>(b.tcb)
            .tcb_resume()
            .expect("start process");
        self.next_pid += 1;
        // Names longer than 16 bytes are cut (on a character boundary) for `ps`.
        let mut cut = name.len().min(16);
        while !name.is_char_boundary(cut) {
            cut -= 1;
        }
        let mut stored = [0; 16];
        stored[..cut].copy_from_slice(&name.as_bytes()[..cut]);
        self.procs[index] = Some(Process {
            pid,
            kind,
            name: stored,
            tcb: b.tcb,
            vspace: b.vspace_slot,
            ep: b.ep,
            cnode: b.cnode,
            ntfn: b.ntfn,
            mmio_next: abi::MMIO,
            fs_frames: Vec::new(),
            exec_frames: Vec::new(),
            brk: abi::HEAP_BASE,
            priority,
            parent,
            leader: false,
        });
        Ok(index)
    }

    fn find(&self, pid: Pid) -> Option<usize> {
        self.procs
            .iter()
            .position(|p| p.as_ref().is_some_and(|p| p.pid == pid))
    }

    /// Ends `pid` and frees everything it held. Unknown PIDs are ignored.
    #[cfg(feature = "selftest")]
    pub fn kill(&mut self, pid: Pid) {
        if let Some(index) = self.find(pid) {
            self.end(index, abi::init::KILLED);
        }
    }

    /// Frees process `index`, wakes whoever waits for it, and keeps its exit code otherwise.
    fn end(&mut self, index: usize, code: i64) {
        let p = self.procs[index].take().expect("live process");
        // Deleting the TCB stops the thread; the VSpace takes its ASID back with it. Its session
        // frames go too, so servers stop seeing them.
        res::with(|r| r.free_owner(owner_of(index))).expect("free process");
        // Its own pending WAITs: the saved reply caps died with its TCB.
        let (mine, rest): (Vec<Waiter>, Vec<Waiter>) =
            self.waiters.drain(..).partition(|w| w.caller == index);
        mine.iter()
            .for_each(|w| res::delete(w.reply).expect("drop reply slot"));
        let (waiting, rest): (Vec<Waiter>, Vec<Waiter>) =
            rest.into_iter().partition(|w| w.target == p.pid);
        self.waiters = rest;
        let woke = !waiting.is_empty();
        for w in waiting {
            let (label, [value]) = Response::ok(code as u64).encode();
            // Sending on a saved reply cap delivers the reply and empties the slot.
            cap::<sel4::cap_type::Endpoint>(w.reply)
                .send_with_mrs(sel4::MessageInfo::new(label, 0, 0, 1), [value]);
            res::with(|r| r.free_slot(w.reply));
        }
        if !woke {
            if self.exited.len() == EXITED_KEPT {
                self.exited.remove(0);
            }
            self.exited.push((p.pid, code));
        }
        if self.foreground == Some(index) {
            let back = p.parent.filter(|&i| self.procs[i].is_some());
            self.set_foreground(back);
        }
        if p.kind == Kind::Program {
            self.client_ended(index);
        }
        if p.kind == Kind::Fs {
            self.fs = None;
            // SAFETY: mapped in start_fs; init and fs only touch it atomically.
            let page = unsafe { &*(INIT_FS_PAGE as *const abi::FsPage) };
            if let Some(client) = page.current.swap(0, Ordering::AcqRel).checked_sub(1) {
                self.fail_call(client as usize);
            }
            self.fs_restarts += 1;
            if self.fs_restarts > FS_RESTARTS {
                log::error!("fs ended with {code}; not restarted ({FS_RESTARTS} restarts)");
            } else {
                log::warn!("fs (pid {}) ended with {code}; restarting it", p.pid);
                if let Err(e) = self.start_fs().and_then(|()| self.reconnect_fs()) {
                    log::error!("cannot restart fs: {e:?}");
                }
            }
        }
        if p.leader && self.shell_image.is_some() {
            log::warn!("shell (pid {}) ended with {code}; restarting it", p.pid);
            if let Err(e) = self.start_shell(self.shell_args) {
                log::error!("cannot restart the shell: {e:?}");
            }
        }
    }

    /// Gives console input to process `index`: written to the page shared with `ui`, then a
    /// signal. Never blocks on `ui`.
    fn set_foreground(&mut self, index: Option<usize>) {
        self.foreground = index;
        if let Some(signal) = self.ui_signal {
            // SAFETY: mapped in start_servers; init and ui only touch it atomically.
            let page = unsafe { &*(INIT_UI_PAGE as *const abi::UiPage) };
            let value = index.map_or(u32::MAX, |i| i as u32);
            page.foreground.store(value, Ordering::Release);
            cap::<sel4::cap_type::Notification>(signal).signal();
        }
    }

    /// Bytes of RAM charged to `pid`.
    #[cfg(feature = "selftest")]
    pub fn ram(&self, pid: Pid) -> Option<u64> {
        let index = self.find(pid)?;
        Some(res::with(|r| r.owner(owner_of(index)).used))
    }

    #[cfg(feature = "selftest")]
    pub fn set_priority(&self, pid: Pid, priority: Priority) -> bool {
        let Some(p) = self.find(pid).and_then(|i| self.procs[i].as_ref()) else {
            return false;
        };
        cap::<sel4::cap_type::Tcb>(p.tcb)
            .tcb_set_priority(TCB.cap(), priority as sel4::Word)
            .is_ok()
    }

    /// Serves messages until `pid` ends; other processes keep being served meanwhile.
    #[cfg(feature = "selftest")]
    pub fn wait(&mut self, pid: Pid) -> Exit {
        loop {
            if let Some(i) = self.exited.iter().position(|&(p, _)| p == pid) {
                let (_, code) = self.exited.remove(i);
                return if code == abi::init::KILLED {
                    Exit::Fault
                } else {
                    Exit::Code(code)
                };
            }
            self.handle_next();
        }
    }

    /// Receives and handles one message: a fault or a request.
    pub fn handle_next(&mut self) {
        let (info, badge) = cap::<sel4::cap_type::Endpoint>(self.ep).recv(());
        if badge & abi::FAULT_BADGE != 0 {
            let index = (badge & !abi::FAULT_BADGE) as usize;
            let Some(p) = self.procs.get(index).and_then(Option::as_ref) else {
                return;
            };
            let (pid, name) = (p.pid, p.name());
            let fault = sel4::with_ipc_buffer(|b| sel4::Fault::new(b, &info));
            match fault {
                sel4::Fault::VmFault(f) => log::warn!(
                    "pid {pid} ({name}): {} at {:#x}, pc {:#x}; killed",
                    if f.is_prefetch() {
                        "instruction fetch fault"
                    } else {
                        "data access fault"
                    },
                    f.addr(),
                    f.ip()
                ),
                other => log::warn!("pid {pid} ({name}): {other:?}; killed"),
            }
            self.end(index, abi::init::KILLED);
            return;
        }
        let index = ipc::badge_client(badge) as usize;
        if self.procs.get(index).is_none_or(Option::is_none) {
            return;
        }
        let words = sel4::with_ipc_buffer(|b| {
            let m = b.msg_regs();
            [m[0], m[1], m[2]]
        });
        let response = match Request::decode(info.label(), words) {
            Some(req) if req.op == Op::Control => match self.control(index, req) {
                Some(r) => r,
                None => return, // no reply now: deferred, or the caller ended
            },
            _ => Response::err(Status::BadRequest),
        };
        let (label, [value]) = response.encode();
        sel4::with_ipc_buffer_mut(|b| {
            b.msg_regs_mut()[0] = value;
            sel4::reply(b, sel4::MessageInfo::new(label, 0, 0, 1));
        });
    }

    /// `init`'s services. `None`: do not reply now.
    fn control(&mut self, index: usize, req: Request) -> Option<Response> {
        let p = self.procs[index].as_ref()?;
        let server = p.kind != Kind::Program;
        Some(match req.handle {
            abi::init::MAP_PCI if server => match self.map_pci(index, req.offset) {
                Ok(va) => Response::ok(va as u64),
                Err(e) => Response::err(e.status()),
            },
            abi::init::PCI_IRQ if server => match self.pci_irq(index, req.offset) {
                Ok(()) => Response::ok(0),
                Err(e) => Response::err(e.status()),
            },
            abi::init::DMA_ALLOC if server => match self.dma_alloc(index, req.offset) {
                Ok(pa) => Response::ok(pa),
                Err(e) => Response::err(e.status()),
            },
            abi::init::POWER_BUTTON if Some(index) == self.devices => match self.fs_power {
                Some(power) if self.fs.is_some() => {
                    cap::<sel4::cap_type::Notification>(power).signal();
                    Response::ok(0)
                }
                _ => Response::err(Status::NotFound),
            },
            abi::init::EXEC_BUFFER => match self.exec_buffer(index, req.offset as usize) {
                Ok(()) => Response::ok(0),
                Err(e) => Response::err(e.status()),
            },
            abi::init::SHELL_IMAGE if Some(index) == self.fs => {
                let image = self.with_exec(index, req.offset as usize, |image| image.to_vec());
                match image {
                    Ok(image) => {
                        self.shell_image = Some(image);
                        Response::ok(0)
                    }
                    Err(e) => Response::err(e.status()),
                }
            }
            abi::init::GETPID => Response::ok(p.pid),
            abi::init::PS => Response::ok(self.ps(index)),
            abi::init::MEMINFO => {
                let free = res::with(|r| r.ram_free());
                let info = abi::MemInfo {
                    total: self.total_ram,
                    free,
                };
                // SAFETY: the caller's session page, mapped in init at spawn; MemInfo is plain data.
                unsafe { session(index).cast::<abi::MemInfo>().write_unaligned(info) };
                Response::ok(0)
            }
            abi::init::INTERRUPT if Some(index) == self.ui => {
                if let Some(fg) = self.foreground
                    && self.procs[fg]
                        .as_ref()
                        .is_some_and(|p| p.kind == Kind::Program && !p.leader)
                {
                    self.end(fg, abi::init::KILLED);
                }
                Response::ok(0)
            }
            abi::init::EXIT => {
                self.end(index, req.offset as i64);
                return None;
            }
            abi::init::GROW => match self.grow(index, req.offset as usize) {
                0 => Response::err(Status::NoMemory),
                start => Response::ok(start as u64),
            },
            abi::init::KILL => match self.find(req.offset) {
                Some(i)
                    if self.procs[i]
                        .as_ref()
                        .is_some_and(|p| p.kind == Kind::Program) =>
                {
                    self.end(i, abi::init::KILLED);
                    Response::ok(0)
                }
                _ => Response::err(Status::NotFound),
            },
            abi::init::WAIT => {
                let target = req.offset;
                if let Some(i) = self.exited.iter().position(|&(p, _)| p == target) {
                    Response::ok(self.exited.remove(i).1 as u64)
                } else if self.find(target).is_some() {
                    let reply = res::with(|r| r.alloc_slot()).ok()?;
                    if abs(reply).save_caller().is_err() {
                        res::with(|r| r.free_slot(reply));
                        return Some(Response::err(Status::BadRequest));
                    }
                    self.waiters.push(Waiter {
                        target,
                        caller: index,
                        reply,
                    });
                    return None;
                } else {
                    Response::err(Status::NotFound)
                }
            }
            abi::init::SPAWN => {
                // SAFETY: init maps every live process's session page there at spawn.
                let shm = unsafe { core::slice::from_raw_parts(session(index), PAGE) };
                let head = core::mem::size_of::<abi::SpawnHeader>();
                // SAFETY: plain data at the start of the page, read unaligned.
                let h = unsafe { (shm.as_ptr() as *const abi::SpawnHeader).read_unaligned() };
                let len = h.strings as usize;
                if head + len > PAGE {
                    self.free_exec(index);
                    return Some(Response::err(Status::TooLarge));
                }
                let text = shm[head..head + len].to_vec();
                let mut strings: Vec<&str> = text
                    .split(|&b| b == 0)
                    .map(|a| core::str::from_utf8(a).unwrap_or("?"))
                    .collect();
                if strings.last() == Some(&"") {
                    strings.pop(); // after the last NUL
                }
                let Some(&argv0) = strings.first() else {
                    self.free_exec(index);
                    return Some(Response::err(Status::BadRequest));
                };
                let name = argv0.rsplit('/').next().unwrap_or(argv0);
                let prio = p.priority;
                let result = self
                    .map_exec(index, req.offset as usize)
                    .and_then(|copies| {
                        // SAFETY: map_exec mapped `req.offset` bytes of the caller's buffer there,
                        // read-only, until unmap_exec below.
                        let image = unsafe {
                            core::slice::from_raw_parts(INIT_EXEC as *const u8, req.offset as usize)
                        };
                        let r = self.spawn_child(
                            image,
                            name,
                            &strings,
                            None,
                            prio,
                            Some(index),
                            h.focus != 0,
                        );
                        unmap_exec(copies);
                        r
                    });
                self.free_exec(index);
                match result {
                    Ok(pid) => Response::ok(pid),
                    Err(e) => Response::err(e.status()),
                }
            }
            _ => Response::err(Status::BadRequest),
        })
    }

    /// The process table as `ProcInfo` records in `index`'s session page; returns their number.
    /// `MAP_PCI`: reads the BAR from the function's configuration page (through a short-lived
    /// copy of the ECAM page `devices` holds), then maps its registers into the caller.
    fn map_pci(&mut self, index: usize, arg: u64) -> Result<usize, SpawnError> {
        let (bdf, bar) = ((arg & 0xff) as usize, (arg >> 8) as usize);
        let page = *self.ecam.get(bdf).ok_or(SpawnError::NoSuchProgram)?;
        if bar >= 6 {
            return Err(SpawnError::NoSuchProgram);
        }
        let (paddr, len) = res::with(|r| -> Result<(u64, u64), SpawnError> {
            let copy = r.alloc_copy(ROOT)?;
            abs(copy)
                .copy(&abs(page), CapRights::all())
                .map_err(kernel)?;
            vspace::map(r, ROOT, VSPACE.cap(), copy, SCRATCH, Rights::Device)?;
            let reg = (SCRATCH + 0x10 + bar * 4) as *mut u32;
            // SAFETY: SCRATCH maps the configuration page; BARs are 32-bit registers. The size
            // probe (all ones, read the mask, restore) is the PCI way and leaves the BAR as it was.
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
            cap::<sel4::cap_type::UnspecifiedPage>(copy)
                .frame_unmap()
                .map_err(kernel)?;
            r.free(copy)?;
            if lo & 1 != 0 {
                return Ok((0, 0)); // I/O space
            }
            let len = if lo & 0x6 == 0x4 {
                (!((mask_hi as u64) << 32 | mask_lo as u64)).wrapping_add(1)
            } else {
                (!mask_lo).wrapping_add(1) as u64
            };
            Ok((((hi as u64) << 32 | lo as u64) & !0xf, len))
        })?;
        if paddr == 0 || len == 0 {
            return Err(SpawnError::NoSuchProgram);
        }
        let p = self.procs[index].as_ref().unwrap();
        let (owner, vspace, va) = (owner_of(index), p.vspace, p.mmio_next);
        res::with(|r| -> Result<(), SpawnError> {
            for off in (0..len as usize).step_by(PAGE) {
                let frame = r.alloc_device(
                    owner,
                    FrameObjectType::GRANULE.blueprint(),
                    paddr + off as u64,
                )?;
                vspace::map(r, owner, cap(vspace), frame, va + off, Rights::Device)?;
            }
            Ok(())
        })?;
        self.procs[index].as_mut().unwrap().mmio_next += (len as usize).next_multiple_of(PAGE);
        Ok(va)
    }

    /// `PCI_IRQ`: the handler cap of INTx line `spi` into the caller's `CAP_IRQ`, signalling its
    /// bound notification with `NOTIFY_IRQ`.
    fn pci_irq(&mut self, index: usize, spi: u64) -> Result<(), SpawnError> {
        let line = (spi as usize)
            .checked_sub(self.pci_irq_base)
            .filter(|&i| i < 4)
            .ok_or(SpawnError::NoSuchProgram)?;
        let p = self.procs[index].as_ref().unwrap();
        let ntfn = p.ntfn.ok_or(SpawnError::NoSuchProgram)?;
        let (owner, cnode) = (owner_of(index), p.cnode);
        let irq = self.pci_irqs[line].ok_or(SpawnError::NoSuchProgram)?;
        if self.pci_irq_holder[line].is_some_and(|h| h != index && self.procs[h].is_some()) {
            return Err(SpawnError::NoSuchProgram); // one driver per line
        }
        res::with(|r| -> Result<(), SpawnError> {
            let irq_ntfn = r.alloc_copy(owner)?;
            abs(irq_ntfn)
                .mint(
                    &abs(ntfn),
                    CapRights::write_only(),
                    abi::NOTIFY_BADGE | abi::NOTIFY_IRQ,
                )
                .map_err(kernel)?;
            cap::<sel4::cap_type::IrqHandler>(irq)
                .irq_handler_set_notification(cap(irq_ntfn))
                .map_err(kernel)?;
            slot_in(cnode, abi::CAP_IRQ)
                .copy(&abs(irq), CapRights::all())
                .map_err(kernel)
        })?;
        self.pci_irq_holder[line] = Some(index);
        Ok(())
    }

    /// `DMA_ALLOC`: one 2 MiB page (physically contiguous) mapped at `abi::DMA`; its address.
    fn dma_alloc(&mut self, index: usize, len: u64) -> Result<u64, SpawnError> {
        if len == 0 || len > abi::DMA_SIZE as u64 {
            return Err(SpawnError::TooManyArgs);
        }
        let p = self.procs[index].as_ref().unwrap();
        let (owner, vspace) = (owner_of(index), p.vspace);
        res::with(|r| {
            let frame = r.alloc(owner, FrameObjectType::LargePage.blueprint())?;
            vspace::map(r, owner, cap(vspace), frame, abi::DMA, Rights::RW)?;
            r.paddr(frame).ok_or(SpawnError::NoSuchProgram)
        })
    }

    /// `EXEC_BUFFER`: `len` bytes of fresh memory at `EXEC` in the caller, replacing a previous
    /// buffer. The caller reads a program's image into it, then calls `SPAWN`.
    fn exec_buffer(&mut self, index: usize, len: usize) -> Result<(), SpawnError> {
        if len == 0 || len > abi::EXEC_MAX {
            return Err(SpawnError::TooManyArgs);
        }
        self.free_exec(index);
        let p = self.procs[index].as_ref().unwrap();
        let (owner, vspace) = (owner_of(index), p.vspace);
        let mut frames = Vec::new();
        let mapped = res::with(|r| -> Result<(), SpawnError> {
            for off in (0..len).step_by(PAGE) {
                frames.push(map_new(r, owner, cap(vspace), abi::EXEC + off, Rights::RW)?);
            }
            Ok(())
        });
        self.procs[index].as_mut().unwrap().exec_frames = frames;
        if mapped.is_err() {
            self.free_exec(index);
        }
        mapped
    }

    /// Frees process `index`'s `EXEC` buffer (unmapping it from the process).
    fn free_exec(&mut self, index: usize) {
        if let Some(p) = self.procs[index].as_mut() {
            let frames = core::mem::take(&mut p.exec_frames);
            res::with(|r| frames.iter().try_for_each(|&f| r.free(f))).expect("free EXEC buffer");
        }
    }

    /// Maps the first `len` bytes of process `index`'s `EXEC` buffer at `INIT_EXEC`, read-only.
    /// Returns the cap copies to give to `unmap_exec`.
    fn map_exec(&self, index: usize, len: usize) -> Result<Vec<Slot>, SpawnError> {
        let frames = &self.procs[index].as_ref().unwrap().exec_frames;
        if len == 0 || len > frames.len() * PAGE {
            return Err(SpawnError::TooManyArgs);
        }
        let mut copies = Vec::new();
        let mapped = res::with(|r| -> Result<(), SpawnError> {
            for (i, &f) in frames.iter().take(len.div_ceil(PAGE)).enumerate() {
                let copy = r.alloc_copy(ROOT)?;
                copies.push(copy);
                abs(copy).copy(&abs(f), CapRights::all()).map_err(kernel)?;
                vspace::map(r, ROOT, VSPACE.cap(), copy, INIT_EXEC + i * PAGE, Rights::R)?;
            }
            Ok(())
        });
        match mapped {
            Ok(()) => Ok(copies),
            Err(e) => {
                unmap_exec(copies);
                Err(e)
            }
        }
    }

    /// Runs `f` on the first `len` bytes of process `index`'s `EXEC` buffer, then frees it.
    fn with_exec<T>(
        &mut self,
        index: usize,
        len: usize,
        f: impl FnOnce(&[u8]) -> T,
    ) -> Result<T, SpawnError> {
        let result = self.map_exec(index, len).map(|copies| {
            // SAFETY: mapped by map_exec until unmap_exec.
            let out = f(unsafe { core::slice::from_raw_parts(INIT_EXEC as *const u8, len) });
            unmap_exec(copies);
            out
        });
        self.free_exec(index);
        result
    }

    fn ps(&self, index: usize) -> u64 {
        let max = PAGE / core::mem::size_of::<abi::ProcInfo>();
        let mut n = 0;
        for (i, p) in self.procs.iter().enumerate() {
            let Some(p) = p else { continue };
            if n == max {
                break;
            }
            let state = if p.kind != Kind::Program {
                abi::state::SERVER
            } else if self.waiters.iter().any(|w| w.caller == i) {
                abi::state::WAITING
            } else {
                abi::state::RUNNING
            };
            let ram = res::with(|r| r.owner(owner_of(i)).used);
            let info = abi::ProcInfo {
                pid: p.pid,
                ram,
                state,
                name: p.name,
            };
            // SAFETY: the caller's session page; records fit in PAGE (`max`).
            unsafe {
                session(index)
                    .cast::<abi::ProcInfo>()
                    .add(n)
                    .write_unaligned(info)
            };
            n += 1;
        }
        n as u64
    }

    /// Maps `bytes` (rounded up to pages) of fresh RAM at the heap top; 0 if out of memory.
    fn grow(&mut self, index: usize, bytes: usize) -> usize {
        let owner = owner_of(index);
        let Some(p) = self.procs[index].as_mut() else {
            return 0;
        };
        let len = bytes.div_ceil(PAGE) * PAGE;
        if len == 0 || p.brk + len > abi::HEAP_BASE + abi::HEAP_MAX {
            return 0;
        }
        let vspace = cap(p.vspace);
        let start = p.brk;
        let mut frames = Vec::with_capacity(len / PAGE);
        for page in (start..start + len).step_by(PAGE) {
            match res::with(|r| map_new(r, owner, vspace, page, Rights::RW)) {
                Ok(frame) => frames.push(frame),
                Err(_) => {
                    // All or nothing: give back what this request already got.
                    res::with(|r| frames.iter().try_for_each(|&f| r.free(f))).expect("free");
                    return 0;
                }
            }
        }
        p.brk += len;
        start
    }
}

/// Undoes `map_exec`: deleting the cap copies unmaps them from `init`.
fn unmap_exec(copies: Vec<Slot>) {
    res::with(|r| copies.iter().try_for_each(|&c| r.free(c))).expect("unmap EXEC view");
}

/// `init`'s mapping of process `index`'s session page.
fn session(index: usize) -> *mut u8 {
    (INIT_SESSIONS + index * PAGE) as *mut u8
}

/// A process being built (not started yet).
struct Built {
    index: usize,
    tcb: Slot,
    vspace_slot: Slot,
    vspace: sel4::cap::VSpace,
    cnode: Slot,
    ep: Slot,
    ntfn: Option<Slot>,
}

/// Slot `slot` of a process's CNode (`cnode` is its slot in init).
fn slot_in(cnode: Slot, slot: usize) -> sel4::AbsoluteCPtr {
    cap::<sel4::cap_type::CNode>(cnode)
        .absolute_cptr_from_bits_with_depth(slot as u64, abi::CNODE_BITS)
}

/// Gives the process stdin/stdout/stderr handles to `ui` and the console session.
fn console(
    r: &mut Allocator<Sel4>,
    p: &Built,
    ui: usize,
    ui_ep: Slot,
    ui_vspace: Slot,
) -> Result<(), SpawnError> {
    let me = p.index as u64;
    for (slot, h) in [
        (abi::CAP_STDIN, 0),
        (abi::CAP_STDOUT, 1),
        (abi::CAP_STDERR, 2),
    ] {
        p.mint(slot, ui_ep, ipc::badge(me, h))?;
    }
    let at = abi::SESSIONS + p.index * abi::SESSION_STRIDE;
    share(
        r,
        owner_of(p.index),
        p.vspace,
        abi::SHM_UI,
        owner_of(ui),
        cap(ui_vspace),
        at,
        abi::SHM_UI_SIZE,
    )
    .map(drop)
}

impl Built {
    fn slot(&self, slot: usize) -> sel4::AbsoluteCPtr {
        slot_in(self.cnode, slot)
    }

    /// Puts a badged copy of endpoint/notification `src` into the process's CNode at `slot`;
    /// Write to send, GrantReply to call (also what a fault endpoint needs).
    fn mint(&self, slot: usize, src: Slot, badge: u64) -> Result<(), SpawnError> {
        let rights = CapRights::new(true, false, false, true);
        self.slot(slot)
            .mint(&abs(src), rights, badge)
            .map_err(kernel)
    }

    /// Puts a plain copy of `src` (any cap in init's CNode) at `slot`.
    fn copy(&self, slot: usize, src: Slot) -> Result<(), SpawnError> {
        self.slot(slot)
            .copy(&abs(src), CapRights::all())
            .map_err(kernel)
    }
}

/// Creates a notification bound to the process's thread (IRQs and wake-ups arrive while it waits
/// on its endpoint). Returns the notification's slot in `init`.
fn bind_notification(
    r: &mut Allocator<Sel4>,
    owner: Owner,
    p: &mut Built,
) -> Result<Slot, SpawnError> {
    let ntfn = r.alloc(owner, ObjectBlueprint::Notification)?;
    cap::<sel4::cap_type::Tcb>(p.tcb)
        .tcb_bind_notification(cap(ntfn))
        .map_err(kernel)?;
    p.ntfn = Some(ntfn);
    Ok(ntfn)
}

/// A shared region of `size` bytes: fresh frames owned by the client, mapped at `client_at` in the
/// client and at `server_at` in the server (`init` included). Cap copies for the server side
/// belong to the client too, so everything goes when the client ends. Returns the client's frames.
#[allow(clippy::too_many_arguments)]
fn share(
    r: &mut Allocator<Sel4>,
    client: Owner,
    client_vspace: sel4::cap::VSpace,
    client_at: usize,
    server: Owner,
    server_vspace: sel4::cap::VSpace,
    server_at: usize,
    size: usize,
) -> Result<Vec<Slot>, SpawnError> {
    let mut frames = Vec::new();
    for off in (0..size).step_by(PAGE) {
        let frame = map_new(r, client, client_vspace, client_at + off, Rights::RW)?;
        frames.push(frame);
        let copy = r.alloc_copy(client)?;
        abs(copy)
            .copy(&abs(frame), CapRights::all())
            .map_err(kernel)?;
        vspace::map(r, server, server_vspace, copy, server_at + off, Rights::RW)?;
    }
    Ok(frames)
}

/// Allocates a frame for a process and maps it, refusing to eat into the system reserve.
fn map_new(
    r: &mut Allocator<Sel4>,
    owner: Owner,
    vspace: sel4::cap::VSpace,
    vaddr: usize,
    rights: Rights,
) -> Result<Slot, ResError> {
    if r.ram_free() < SYSTEM_RESERVE + PAGE as u64 {
        return Err(ResError::OutOfMemory);
    }
    let frame = r.alloc(owner, FrameObjectType::GRANULE.blueprint())?;
    vspace::map(r, owner, vspace, frame, vaddr, rights).inspect_err(|_| {
        let _ = r.free(frame);
    })?;
    Ok(frame)
}

/// Runs `fill` on a frame through a temporary mapping in `init`, then unmaps it. A frame that
/// will be executed is made visible to instruction fetches: aarch64 caches are not coherent
/// between data and instructions (Apple cores happen to keep them so; other cores do not).
fn fill_frame(
    r: &mut Allocator<Sel4>,
    frame: Slot,
    executable: bool,
    fill: impl FnOnce(&mut [u8]),
) -> Result<(), ResError> {
    vspace::map(r, ROOT, VSPACE.cap(), frame, SCRATCH, Rights::RW)?;
    // SAFETY: SCRATCH maps `frame` read-write right now, and nothing else uses SCRATCH.
    fill(unsafe { core::slice::from_raw_parts_mut(SCRATCH as *mut u8, PAGE) });
    if executable {
        match sel4::with_ipc_buffer_mut(|b| {
            b.inner_mut()
                .seL4_ARM_Page_Unify_Instruction(cptr(frame).bits(), 0, PAGE as _)
        }) {
            0 => {}
            e => return Err(ResError::Kernel(e)),
        }
    }
    cap::<sel4::cap_type::UnspecifiedPage>(frame)
        .frame_unmap()
        .map_err(crate::kernel::err)
}

fn rights(flags: u32) -> Result<Rights, SpawnError> {
    let (w, x) = (flags & elf::PF_W != 0, flags & elf::PF_X != 0);
    match (w, x) {
        (true, true) => Err(SpawnError::WriteExecute),
        (true, false) => Ok(Rights::RW),
        (false, true) => Ok(Rights::RX),
        (false, false) => Ok(Rights::R),
    }
}

/// Builds the process: address space, image, stack, IPC buffer, arguments, CNode, own endpoint
/// and thread (configured, not started). Everything is allocated to `owner`; on error the caller
/// frees the owner.
fn build(
    owner: Owner,
    index: usize,
    image: &[u8],
    strings: &[&str],
    priority: u8,
) -> Result<Built, SpawnError> {
    let elf = elf::Elf::parse(image).map_err(SpawnError::BadElf)?;
    let segments: Vec<elf::Segment> = elf
        .segments()
        .collect::<Result<_, _>>()
        .map_err(SpawnError::BadElf)?;
    // Pages of the image with the union of the flags of the segments that touch them.
    let mut pages: Vec<(usize, u32)> = Vec::new();
    for s in &segments {
        for page in (s.vaddr / PAGE * PAGE..s.vaddr + s.mem_size).step_by(PAGE) {
            match pages.iter_mut().find(|(v, _)| *v == page) {
                Some((_, f)) => *f |= s.flags,
                None => pages.push((page, s.flags)),
            }
        }
    }

    let mut argbuf = [0u8; PAGE];
    let mut len = 0;
    for a in strings {
        let end = len + a.len() + 1;
        if end > PAGE {
            return Err(SpawnError::TooManyArgs);
        }
        argbuf[len..end - 1].copy_from_slice(a.as_bytes());
        len = end;
    }

    res::with(|r| -> Result<Built, SpawnError> {
        let vspace_slot = r.alloc(owner, TranslationTableObjectType::VSpace.blueprint())?;
        let vspace = cap::<sel4::cap_type::VSpace>(vspace_slot);
        ASID_POOL
            .cap()
            .asid_pool_assign(vspace)
            .map_err(|e| match e {
                sel4::Error::DeleteFirst => SpawnError::TooManyProcesses,
                e => kernel(e),
            })?;

        for &(page, flags) in &pages {
            let frame = r.alloc(owner, FrameObjectType::GRANULE.blueprint())?;
            fill_frame(r, frame, flags & elf::PF_X != 0, |dst| {
                for s in &segments {
                    // The part of this segment's file data that falls into this page.
                    let from = s.vaddr.max(page);
                    let to = (s.vaddr + s.data.len()).min(page + PAGE);
                    if from < to {
                        dst[from - page..to - page]
                            .copy_from_slice(&s.data[from - s.vaddr..to - s.vaddr]);
                    }
                }
            })?;
            vspace::map(r, owner, vspace, frame, page, rights(flags)?)?;
        }
        for page in (abi::STACK_TOP - abi::STACK_SIZE..abi::STACK_TOP).step_by(PAGE) {
            map_new(r, owner, vspace, page, Rights::RW)?;
        }
        let ipc = map_new(r, owner, vspace, abi::IPC_BUFFER, Rights::RW)?;
        let arg_frame = r.alloc(owner, FrameObjectType::GRANULE.blueprint())?;
        fill_frame(r, arg_frame, false, |dst| dst.copy_from_slice(&argbuf))?;
        vspace::map(r, owner, vspace, arg_frame, abi::ARGS, Rights::R)?;

        let cnode = r.alloc(
            owner,
            ObjectBlueprint::CNode {
                size_bits: abi::CNODE_BITS,
            },
        )?;
        let ep = r.alloc(owner, ObjectBlueprint::Endpoint)?;
        let tcb = r.alloc(owner, ObjectBlueprint::Tcb)?;
        let built = Built {
            index,
            tcb,
            vspace_slot,
            vspace,
            cnode,
            ep,
            ntfn: None,
        };
        built.copy(abi::CAP_SERVE, ep)?;
        let thread = cap::<sel4::cap_type::Tcb>(tcb);
        thread
            .tcb_configure(
                sel4::CPtr::from_bits(abi::CAP_FAULT as u64),
                cap(cnode),
                sel4::CNodeCapData::new(0, sel4::WORD_SIZE - abi::CNODE_BITS),
                vspace,
                abi::IPC_BUFFER as sel4::Word,
                cap(ipc),
            )
            .map_err(kernel)?;
        thread
            .tcb_set_priority(TCB.cap(), priority as sel4::Word)
            .map_err(kernel)?;
        let mut ctx = sel4::UserContext::default();
        *ctx.pc_mut() = elf.entry as sel4::Word;
        *ctx.sp_mut() = abi::STACK_TOP as sel4::Word;
        *ctx.c_param_mut(0) = len as sel4::Word;
        thread
            .tcb_write_all_registers(false, &mut ctx)
            .map_err(kernel)?;
        Ok(built)
    })
}
