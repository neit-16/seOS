//! Process manager: starts programs from the ELF images built into `init`, connects them to the
//! system services, serves `init`'s own requests (handle protocol, `abi::init`), handles faults,
//! and frees everything a process held when it ends.
//!
//! Every object of a process (and every cap copy made for it) is charged to its own allocator
//! owner, so `free_owner` is the whole cleanup: no per-cap bookkeeping, no RAII. A session is a
//! badged endpoint cap in the client's CNode plus a region shared with the server; the region's
//! frames belong to the client, so they disappear from the server when the client ends.

use abi::PAGE;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;
use ipc::{Op, Request, Response, Status};
use resource::{Allocator, Error as ResError, Owner, Slot};
use sel4::init_thread::slot::{ASID_POOL, SMC, TCB, VSPACE};
use sel4::{CapRights, FrameObjectType, ObjectBlueprint, TranslationTableObjectType};

use caps::{map_new, share};

use crate::kernel::{Sel4, abs, cap, code, cptr};
use crate::res::{self, ROOT};
use crate::vspace::{self, Rights};

pub type Pid = u64;

/// The system servers: all `init` embeds. Programs come from the disk (`/bin`).
pub(crate) static UI: &[u8] = include_bytes!(env!("UI_ELF"));
pub(crate) static DEVICES: &[u8] = include_bytes!(env!("DEVICES_ELF"));
pub(crate) static FS: &[u8] = include_bytes!(env!("FS_ELF"));
/// The network card driver (ADR-35): one process per card.
pub(crate) static NIC: &[u8] = include_bytes!(env!("NIC_ELF"));
pub(crate) static BLK: &[u8] = include_bytes!(env!("BLK_ELF"));
/// The USB host: xHCI and HID (ADR-49).
pub(crate) static USB: &[u8] = include_bytes!(env!("USB_ELF"));
pub(crate) static DMAGUARD: &[u8] = include_bytes!(env!("DMAGUARD_ELF"));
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
    "ipc-slow",
    "greet",
    "typing",
    "parent",
];

/// Owners 0 and 1 are `ROOT` and `TEST`; each process gets one of the rest.
const FIRST_OWNER: usize = 2;
const MAX_PROCESSES: usize = resource::MAX_OWNERS - FIRST_OWNER;
/// RAM pool of each program: none since ADR-39. Programs take what is free, but
/// never the reserve (`resource::Allocator::set_reserve`).
pub const PROCESS_LIMIT: u64 = u64::MAX;
/// RAM pool of each system server: their whole budget, fixed at start.
const SERVER_LIMIT: u64 = 2 << 20;
/// RAM that programs can never take, on top of what each service may still take up
/// to its budget (ADR-39): for `init` itself and what it builds.
pub const SYSTEM_RESERVE: u64 = 8 << 20;
/// A large page (heap growth in 2 MiB pieces).
const LARGE: usize = 2 << 20;
/// Where `init` maps a frame for a moment to fill it.
const SCRATCH: usize = 0x60_0000_0000;
/// `init`'s side of each process's `init` session: one page per process index.
const INIT_SESSIONS: usize = 0x61_0000_0000;
/// `init`'s mapping of the page it shares with `ui`.
pub(crate) const INIT_UI_PAGE: usize = 0x62_0000_0000;
/// `init`'s mapping of the page it shares with `fs` (clients that ended).
pub(crate) const INIT_FS_PAGE: usize = 0x62_0000_1000;
/// `init`'s view of a caller's `EXEC` buffer while it builds a process from it.
const INIT_EXEC: usize = 0x64_0000_0000;
/// The same for a buffer in large pages (`abi::EXEC_LARGE`).
const INIT_EXEC_LARGE: usize = INIT_EXEC + abi::EXEC_MAX;
/// `init`'s mapping of the page it shares with `devices` (its timer, `devices`' waiters).
pub(crate) const INIT_DEV_PAGE: usize = 0x62_0000_2000;
/// `init`'s mapping of the page it shares with `net`.
pub(crate) const INIT_NET_PAGE: usize = 0x62_0000_3000;
/// `init`'s mapping of the `HidPage`: it marks the ended clients of `usb` there.
const INIT_HID_PAGE: usize = 0x62_0000_5000;

/// Passive servers given their own scheduling context back when a program ended under them
/// (ADR-50), for the self-test.
pub static RESCUES: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
/// `init`'s mapping of the system log ring it shares with `fs` (`abi::LOG_PAGES` pages).
pub(crate) const INIT_LOG: usize = 0x62_0010_0000;
/// Exit codes kept for a later `wait`.
const EXITED_KEPT: usize = 64;

/// Fixed priorities (ADR-14): `init` 255, then `ui`, `devices`, then programs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    Focus = 60,
    #[cfg(feature = "selftest")]
    Background = 50,
}
pub(crate) const PRIO_UI: u8 = 200;
/// Above `ui` since 0.7.0 (ADR-14, amended): a program sending requests to `ui` without pause
/// runs `ui` (passive, ADR-50) at 200 on its own scheduling context. `devices`, below, starved,
/// `svcmgr` could not feed the software watchdog, and the machine reset after 45 s.
pub(crate) const PRIO_DEVICES: u8 = 201;
/// `svcmgr` (ADR-46): with `devices`, so that it feeds the watchdog whatever runs below. Its
/// children run as programs (`Priority::Focus`), not at its priority.
pub(crate) const PRIO_SVCMGR: u8 = PRIO_DEVICES;
/// `devices`' timer thread (ADR-47): above every service, so wake-ups are on time; its
/// scheduling context limits it to 200 µs a period.
pub(crate) const PRIO_TIMER: u8 = 250;
/// ADR-61: `devices`' software watchdog thread, at `init`'s own priority: a spinning
/// `init` (its 10 ms round-robin slice) still lets it run each second; below, it would starve.
pub(crate) const PRIO_WATCHDOG: u8 = 255;
pub(crate) const PRIO_FS: u8 = 185;
/// The same as `fs`: drivers sharing a PCIe line must not starve each other. If one has to
/// wait (a new `net` starting while its card holds the shared line), round robin still gives it
/// the CPU (ADR-24).
pub(crate) const PRIO_NET: u8 = PRIO_FS;
/// A card's driver: the same as `net` (and `fs`, whose line it may share, ADR-24). `net`'s
/// doorbell then wakes it without preempting `net`, so it sends the frames of a whole pass at
/// once; one above `net`, it ran for each frame (two switches a frame: VirtualBox downloads
/// at 13-15 MB/s instead of 19-25).
pub(crate) const PRIO_NIC: u8 = PRIO_NET;
/// The disk's driver: the same as `fs`, for the reasons `nic` is `net`'s: `fs`'s
/// doorbell wakes it without preempting `fs`, and it may share the disk's line with `nic`.
pub(crate) const PRIO_BLK: u8 = PRIO_FS;
/// The USB host: the same, as it may share a line with them (ADR-24). Its doorbell
/// wakes `ui`, above it, at once.
pub(crate) const PRIO_USB: u8 = PRIO_FS;
/// `dmaguard`, passive (ADR-50), runs at the priority of its highest caller.
pub(crate) const PRIO_GUARD: u8 = PRIO_UI;
/// ADR-54: `sysinit`, above the drivers whose shared INTx lines it serves.
pub(crate) const PRIO_SYSINIT: u8 = PRIO_FS + 1;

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
            SpawnError::Resource(ResError::OutOfMemory | ResError::OutOfSlots)
            | SpawnError::TooManyProcesses => Status::NoMemory,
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

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Kind {
    #[default]
    Program,
    Ui,
    Devices,
    Fs,
    Net,
    /// The driver of network card `i`.
    Nic(u8),
    /// The disk's driver (ADR-48).
    Blk,
    /// The USB host (ADR-49).
    Usb,
    /// ADR-51: the DMA guard.
    Dmaguard,
    /// ADR-54: starts the servers, holds their devices.
    Sysinit,
}

#[derive(Default)]
pub(crate) struct Process {
    pub(crate) pid: Pid,
    pub(crate) kind: Kind,
    name: [u8; 16],
    pub(crate) tcb: Slot,
    /// Its scheduling context; a passive server's is bound to its notification (ADR-50).
    sc: Slot,
    passive: bool,
    pub(crate) vspace: Slot,
    /// The process's own endpoint (`CAP_SERVE`): where its clients send.
    pub(crate) ep: Slot,
    pub(crate) cnode: Slot,
    /// Its CNode has `2^cnode_bits` slots.
    pub(crate) cnode_bits: usize,
    /// Programs: their ready notification (`CAP_READY`, ADR-30), and `init`'s badged send cap
    /// to it (`poll::FROM_INIT`).
    ready: Option<(Slot, Slot)>,
    /// Servers: the notification bound to the thread.
    pub(crate) ntfn: Option<Slot>,
    /// Servers, and programs that serve (`REPLIES`): the reply objects at `CAP_REPLY_*` (init
    /// keeps these originals; 0: none): calls still bound to them when it dies end with
    /// `Closed` (ADR-47).
    replies: [Slot; abi::CAP_REPLY_COUNT],
    /// The frames of its `fs` and console sessions, to share again with a restarted server.
    pub(crate) fs_frames: Vec<Slot>,
    pub(crate) ui_frames: Vec<Slot>,
    net_frames: Vec<Slot>,
    /// Its session with `usb` (`init::USB_CONNECT`): empty until it asks.
    usb_frames: Vec<Slot>,
    /// The frames of its `EXEC` buffer (`EXEC_BUFFER`), freed by the next `SPAWN`.
    exec_frames: Vec<Slot>,
    /// The untyped piece a large `EXEC` buffer's frames were cut from.
    exec_piece: Option<Slot>,
    /// its `EXEC` buffer is in large pages, at `abi::EXEC_LARGE`.
    exec_large: bool,
    /// The frames of its scratch memory (`SCRATCH`), freed when it asks for none.
    scratch_frames: Vec<Slot>,
    /// ADR-42: its code region (`CODE`): frames, and whether each is a large page.
    code_frames: Vec<(Slot, bool)>,
    /// `CODE_SEAL` checked the region's signature: it is read-only and executable for good.
    code_sealed: bool,
    /// replaced by `exec` with this process, which has its PID; this one ends when
    /// that one has its standard streams (`EXEC_DONE`) or ends.
    replaced_by: Option<usize>,
    /// Programs: its surface memory and `ui`'s mappings of it (`SURFACE`). `ui`: its
    /// framebuffer (`FRAMEBUFFER`). Freed when replaced.
    display: Vec<Slot>,
    /// Who it runs as: carried in its badges, so servers know without asking.
    uid: u32,
    gid: u32,
    /// The user who started it, when it runs as another (a privileged program).
    ruid: u32,
    /// Top of the heap (`GROW`).
    brk: usize,
    /// The heap's frames and where they are mapped, for `SHRINK`.
    heap: Vec<(usize, Slot)>,
    priority: u8,
    parent: Option<usize>,
    /// The shell `init` started: restarted when it ends, never ended by Ctrl+C.
    leader: bool,
    /// Its terminal on `ui` (0: the console), inherited from its parent.
    tty: u8,
    /// The user's desktop session (`SpawnHeader::session`): its console badges say so.
    session: bool,
    /// A daemon (`SpawnHeader::daemon`): its badges say so (`ipc::BADGE_DAEMON`).
    daemon: bool,
}

impl Process {
    /// Its badge on a server (`fs`, `net`, `devices`): its user, and whether it may take the
    /// daemons' share (a daemon, or a system service).
    fn client_badge(&self, index: usize) -> u64 {
        let mark = if self.daemon || self.kind != Kind::Program {
            ipc::BADGE_DAEMON
        } else {
            0
        };
        ipc::badge_with_uid(index as u64, 0, self.uid as u64) | mark
    }
}

impl Process {
    fn name(&self) -> &str {
        let len = self.name.iter().position(|&b| b == 0).unwrap_or(16);
        core::str::from_utf8(&self.name[..len]).unwrap_or("?")
    }
}

fn ui_page() -> &'static abi::UiPage {
    // SAFETY: mapped at INIT_UI_PAGE in start_servers before any use; fields are atomics.
    unsafe { &*(INIT_UI_PAGE as *const abi::UiPage) }
}

fn hid_page() -> &'static abi::HidPage {
    // SAFETY: mapped at INIT_HID_PAGE in Processes::hid_page before any use; all atomics.
    unsafe { &*(INIT_HID_PAGE as *const abi::HidPage) }
}

pub(crate) fn net_page() -> &'static abi::NetPage {
    // SAFETY: mapped at INIT_NET_PAGE in start_net before any use; fields are atomics.
    unsafe { &*(INIT_NET_PAGE as *const abi::NetPage) }
}

pub(crate) fn dev_page() -> &'static abi::DevPage {
    // SAFETY: mapped at INIT_DEV_PAGE in start_servers before any use; fields are atomics.
    unsafe { &*(INIT_DEV_PAGE as *const abi::DevPage) }
}

/// A process blocked in `WAIT`: its saved reply cap.
struct Waiter {
    target: Pid,
    caller: usize,
    reply: Slot,
    /// `ANY_CHILD` with a timeout: the counter value it ends at with `TimedOut`.
    due: Option<u64>,
}

/// Log lines that programs can cause at will (their faults, their refused requests): at most
/// `PER_SECOND` a second, so a program cannot flood the system log. The rest are counted.
#[derive(Default)]
struct LogLimit {
    window: u64,
    lines: u32,
    dropped: u32,
}

impl LogLimit {
    const PER_SECOND: u32 = 20;

    /// Whether to log one more such line now.
    fn allow(&mut self) -> bool {
        let (now, hz) = (crate::counter(), crate::counter_hz());
        if now.saturating_sub(self.window) >= hz {
            // shortcut: the count is reported with the next such line, not when the flood stops.
            if self.dropped > 0 {
                log::warn!(
                    "{} messages caused by programs were not logged",
                    self.dropped
                );
            }
            (self.window, self.lines, self.dropped) = (now, 0, 0);
        }
        self.lines += 1;
        if self.lines > Self::PER_SECOND {
            self.dropped += 1;
        }
        self.lines <= Self::PER_SECOND
    }
}

pub struct Processes {
    /// ADR-54: `sysinit`, the send cap to its notification (`SysPage` events), the
    /// IRQ handlers made for it (by GIC interrupt), what it may free (`OBJ_FREE`), the server
    /// kinds started so far (a second start is a restart), and `/sbin/net`'s image.
    pub(crate) sysinit: Option<usize>,
    pub(crate) sysinit_signal: Option<Slot>,
    pub(crate) irqs: Vec<(usize, Slot)>,
    /// Each object `sysinit` may free: its handle first, then a piece's frames.
    pub(crate) obj_handles: Vec<Vec<Slot>>,
    pub(crate) started: Vec<Kind>,
    pub(crate) net_image: Option<Vec<u8>>,
    /// `create_held`: the next process is built but not started (`run`).
    hold: bool,
    /// `SERVER_DROP`: the process ending now is not a crash.
    pub(crate) quiet: bool,
    pub(crate) ep: Slot,
    /// The reply object the next request's caller is bound to (MCS); a deferred `WAIT` keeps it.
    pub(crate) reply: Slot,
    noisy: LogLimit,
    /// On the heap: `init`'s stack has no guard page, and the table is about 30 KB.
    pub(crate) procs: Vec<Option<Process>>,
    pub(crate) next_pid: Pid,
    pub(crate) ui: Option<usize>,
    pub(crate) devices: Option<usize>,
    pub(crate) fs: Option<usize>,
    /// The page shared with `fs`, and the send cap to its notification (`NOTIFY_CLIENTS`).
    pub(crate) fs_page: Option<Slot>,
    pub(crate) fs_signal: Option<Slot>,
    /// Send cap to `fs`'s notification with `NOTIFY_POWER` (the power button).
    pub(crate) fs_power: Option<Slot>,
    /// Signal cap to `fs`: the system log has new records.
    pub(crate) fs_log: Option<Slot>,
    /// The system log ring's frames.
    pub(crate) log_frames: Vec<Slot>,
    /// `net`: its process, the page it shares with `init`, the send cap to its
    /// notification (`NOTIFY_CLIENTS`).
    pub(crate) net: Option<usize>,
    pub(crate) net_page: Option<Slot>,
    pub(crate) net_signal: Option<Slot>,
    /// ADR-49: `usb`, and the page of input events it shares with `ui`, made once,
    /// owned by `init`.
    pub(crate) usb: Option<usize>,
    pub(crate) hid_page: Option<Slot>,
    /// Send cap to `usb`'s notification with `NOTIFY_CLIENTS`.
    pub(crate) usb_signal: Option<Slot>,
    /// Objects that outlive a server, so it can start again: `ui`'s page, the IRQ handlers
    /// (created while `init` still held IRQControl), `devices`' page, `init`'s notification.
    pub(crate) ui_page: Option<Slot>,
    pub(crate) dev_page: Option<Slot>,
    /// Send cap to `devices`' notification (`NOTIFY_INIT_TIMER`).
    pub(crate) dev_signal: Option<Slot>,
    pub(crate) init_ntfn: Option<Slot>,
    /// The service manager's table.
    pub services: Vec<crate::services::Service>,
    /// ADR-42: the keys trusted to sign compiled modules (`/etc/aot-keys`, from fs).
    pub(crate) aot_keys: Vec<[u8; 32]>,
    /// Set while `svc restart` ends a service: no crash is counted.
    pub(crate) manual: bool,
    /// The leader's image (`/bin/login`), from `fs` (`LEADER_IMAGE`); kept to start it again.
    pub(crate) leader_image: Option<Vec<u8>>,
    /// ADR-46: the service manager: its image (`SVCMGR_IMAGE`, kept to start it
    /// again), its process while it runs, when to start it again after it ended, and the
    /// processes it left (its children), which the next one takes over.
    pub(crate) svcmgr_image: Option<Vec<u8>>,
    pub(crate) svcmgr: Option<usize>,
    pub(crate) svcmgr_due: Option<u64>,
    pub(crate) svcmgr_orphans: Vec<usize>,
    /// Send cap to `ui`'s notification (`NOTIFY_LOG`).
    pub(crate) ui_signal: Option<Slot>,
    /// `devices` said it is up (`DEVICES_READY`): `ui` may call it.
    pub(crate) devices_ready: bool,
    /// Per terminal: the process that gets its input.
    pub(crate) foreground: [Option<usize>; abi::TTYS],
    /// The process whose window has the focus (`FOCUS`), running a step above the others.
    pub(crate) focused: Option<usize>,
    /// Ended processes nobody waited for yet: pid, exit code, parent's pid (0: none).
    pub(crate) exited: Vec<(Pid, i64, Pid)>,
    waiters: Vec<Waiter>,
    /// RAM at boot, for `MEMINFO`.
    pub(crate) total_ram: u64,
    /// Arguments for the shell when (re)started.
    pub(crate) leader_args: &'static [&'static str],
}

/// A request's reply from its result.
fn answer(r: Result<u64, SpawnError>) -> Response {
    r.map_or_else(|e| Response::err(e.status()), Response::ok)
}

pub(crate) fn owner_of(index: usize) -> Owner {
    (FIRST_OWNER + index) as Owner
}

pub(crate) fn kernel(e: sel4::Error) -> SpawnError {
    SpawnError::Resource(ResError::Kernel(code(e)))
}

impl Processes {
    pub fn new(total_ram: u64) -> Self {
        let ep = res::with(|r| r.alloc(ROOT, ObjectBlueprint::Endpoint)).expect("init endpoint");
        let reply = res::with(|r| r.alloc(ROOT, ObjectBlueprint::Reply)).expect("init reply");
        Processes {
            ep,
            reply,
            sysinit: None,
            sysinit_signal: None,
            irqs: Vec::new(),
            obj_handles: Vec::new(),
            started: Vec::new(),
            net_image: None,
            hold: false,
            quiet: false,
            procs: (0..MAX_PROCESSES).map(|_| None).collect(),
            next_pid: 1,
            noisy: LogLimit::default(),
            ui: None,
            devices: None,
            fs: None,
            fs_page: None,
            fs_signal: None,
            fs_power: None,
            fs_log: None,
            log_frames: Vec::new(),
            net: None,
            net_page: None,
            net_signal: None,
            usb: None,
            hid_page: None,
            usb_signal: None,
            ui_page: None,
            dev_page: None,
            dev_signal: None,
            init_ntfn: None,
            services: crate::services::table(),
            aot_keys: Vec::new(),
            manual: false,
            leader_image: None,
            svcmgr_image: None,
            svcmgr: None,
            svcmgr_due: None,
            svcmgr_orphans: Vec::new(),
            ui_signal: None,
            devices_ready: false,
            foreground: [None; abi::TTYS],
            focused: None,
            exited: Vec::new(),
            waiters: Vec::new(),
            total_ram,
            leader_args: &[],
        }
    }

    /// Starts the shell with the console's input; `init` restarts it whenever it ends.
    /// Serves requests until `fs` has sent the shell's image (it does so once it has mounted
    /// the disk).
    pub fn wait_leader_image(&mut self) {
        if self.leader_image.is_none() {
            log::info!("waiting for fs to load /bin/login");
        }
        while self.leader_image.is_none() {
            self.handle_next();
        }
    }

    /// Test builds: serves requests until `net` runs (its start must not overlap measurements).
    #[cfg(feature = "selftest")]
    pub fn wait_net(&mut self) {
        while self.net.is_none() {
            self.handle_next();
        }
    }

    /// Starts the console's leader, `/bin/login`, from the image `fs` sent after mounting.
    pub fn start_leader(&mut self, args: &'static [&'static str]) -> Result<Pid, SpawnError> {
        self.leader_args = args;
        self.wait_leader_image();
        let image = self.leader_image.take().unwrap();
        let mut strings = alloc::vec!["login"];
        strings.extend_from_slice(args);
        // Its budget from the service table (`memory`).
        let limit = self.memory_of(Kind::Program);
        let started = self.spawn_child(
            &image,
            "login",
            &strings,
            None,
            Priority::Focus as u8,
            None,
            true,
            (0, 0, 0),
            limit,
            Some(0),
            0,
        );
        self.leader_image = Some(image);
        let pid = started?;
        let index = self.find(pid).expect("just started");
        if let Some(p) = self.procs[index].as_mut() {
            p.leader = true;
        }
        self.service_started(crate::services::Which::Login, index);
        self.first_svcmgr();
        Ok(pid)
    }

    /// The first `svcmgr`, once its image is here and `login` runs: after the boot (and a test
    /// build's process tests, whose leak counts its daemons would upset), as `svcd` was.
    fn first_svcmgr(&mut self) {
        let login = self
            .services
            .iter()
            .any(|s| s.which == crate::services::Which::Login && s.index.is_some());
        if login
            && self.svcmgr_image.is_some()
            && self.svcmgr.is_none()
            && self.svcmgr_due.is_none()
            && let Err(e) = self.start_svcmgr()
        {
            log::error!("cannot start svcmgr: {e:?}");
        }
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

    /// System servers running (the ASID self-test).
    #[cfg(feature = "selftest")]
    pub fn servers(&self) -> usize {
        self.procs
            .iter()
            .flatten()
            .filter(|p| p.kind != Kind::Program)
            .count()
    }

    /// Once `devices` is up (`DEVICES_READY`), `ui` gets a handle to it (sleeps, its timers'
    /// alarm) and `devices` a send cap for that alarm.
    /// Earlier, `ui` calling `devices` while `devices` prints through `ui` would deadlock.
    pub(crate) fn give_ui_devices(&mut self) -> Result<(), SpawnError> {
        let (Some(ui), Some(devices), true) = (self.ui, self.devices, self.devices_ready) else {
            return Ok(());
        };
        let u = self.procs[ui].as_ref().unwrap();
        let d = self.procs[devices].as_ref().unwrap();
        let (ui_cnode, ui_ntfn) = (u.cnode, u.ntfn.ok_or(SpawnError::NoSuchProgram)?);
        let (dev_ep, dev_cnode) = (d.ep, d.cnode);
        let slot = slot_in(ui_cnode, S, abi::CAP_DEVICES);
        let _ = slot.delete();
        slot.mint(
            &abs(dev_ep),
            CapRights::new(true, false, false, true),
            ipc::badge(ui as u64, 0),
        )
        .map_err(kernel)?;
        let alarm = slot_in(dev_cnode, S, abi::CAP_UI_ALARM);
        let _ = alarm.delete();
        send_only(alarm, ui_ntfn, abi::NOTIFY_TIMER)?;
        Ok(())
    }

    /// The page of input events `usb` and `ui` share (ADR-49), made the first time either starts
    /// and kept for good, so events and the ring's positions outlive a restart of either.
    pub(crate) fn hid_page(&mut self) -> Result<Slot, SpawnError> {
        if self.hid_page.is_none() {
            self.hid_page = Some(self.kept_page(INIT_HID_PAGE)?);
        }
        Ok(self.hid_page.unwrap())
    }

    /// Programs connected to the `usb` before (USB pipes): their handles and sessions again.
    pub(crate) fn usb_sessions(&mut self) -> Result<(), SpawnError> {
        let connected: Vec<usize> = (0..self.procs.len())
            .filter(|&j| {
                self.procs[j]
                    .as_ref()
                    .is_some_and(|p| !p.usb_frames.is_empty())
            })
            .collect();
        for j in connected {
            self.usb_session(j)?;
        }
        Ok(())
    }

    /// The pages `init` shares with `ui`, `fs`, `net` (made once, kept across restarts).
    pub(crate) fn ui_page(&mut self) -> Result<Slot, SpawnError> {
        if let Some(page) = self.ui_page {
            return Ok(page);
        }
        let page = self.kept_page(INIT_UI_PAGE)?;
        ui_page()
            .foreground
            .iter()
            .for_each(|f| f.store(u32::MAX, Ordering::Release));
        self.ui_page = Some(page);
        Ok(page)
    }

    pub(crate) fn fs_page(&mut self) -> Result<Slot, SpawnError> {
        if self.fs_page.is_none() {
            self.fs_page = Some(self.kept_page(INIT_FS_PAGE)?);
        }
        Ok(self.fs_page.unwrap())
    }

    pub(crate) fn net_page(&mut self) -> Result<Slot, SpawnError> {
        if self.net_page.is_none() {
            self.net_page = Some(self.kept_page(INIT_NET_PAGE)?);
        }
        Ok(self.net_page.unwrap())
    }

    fn kept_page(&mut self, at: usize) -> Result<Slot, SpawnError> {
        res::with(|r| -> Result<Slot, SpawnError> {
            let page = r.alloc(ROOT, FrameObjectType::GRANULE.blueprint())?;
            vspace::map(r, ROOT, VSPACE.cap(), page, at, Rights::RW)?;
            Ok(page)
        })
    }

    /// Before `devices` is freed: the SMC cap comes back to `init`.
    fn take_back_controls(&mut self, p: &Process) {
        let cnode = p.cnode;
        let back = |slot: usize, to: Slot| abs(to).move_(&slot_in(cnode, S, slot));
        if back(abi::CAP_SMC, SMC.cptr().bits() as Slot).is_err() {
            log::error!("devices: cannot take back the SMC cap; it will not start again");
        }
    }

    /// Asks `fs` for `/sbin/net` (`FsPage::want_net`, then a signal): `init` never calls `fs`.
    fn want_net(&mut self) {
        if let Some(signal) = self.fs_signal.filter(|_| self.fs.is_some()) {
            // SAFETY: mapped in start_fs; init and fs only touch it atomically.
            let page = unsafe { &*(INIT_FS_PAGE as *const abi::FsPage) };
            page.want_net.store(1, Ordering::Release);
            cap::<sel4::cap_type::Notification>(signal).signal();
        }
    }

    fn service_stopped(&self, which: crate::services::Which) -> bool {
        self.services.iter().any(|s| s.which == which && s.stopped)
    }

    /// The memory budget of a system service, from the service table.
    /// A service's CPU budget and period, in µs (`cpu` in `services.conf`; ADR-47).
    pub(crate) fn cpu_of(&self, kind: Kind) -> Option<(u64, u64)> {
        let which = crate::sys::which_of(kind)?;
        let s = self.services.iter().find(|s| s.which == which)?;
        s.cpu.map(|(b, p)| (b as u64, p as u64))
    }

    pub(crate) fn memory_of(&self, kind: Kind) -> u64 {
        // Programs: login's budget.
        let which = crate::sys::which_of(kind).unwrap_or(crate::services::Which::Login);
        self.services
            .iter()
            .find(|s| s.which == which)
            .map_or(SERVER_LIMIT, |s| (s.memory_kib as u64) << 10)
    }

    /// The service at position `pos` of `svc list` (`SVC_LIST`), which leaves out those with
    /// nothing to run on (cards not found; `usb` without a controller).
    fn service_at(&self, pos: u64) -> Option<usize> {
        let pos = usize::try_from(pos).ok()?;
        (0..self.services.len())
            .filter(|&i| self.services[i].present)
            .nth(pos)
    }

    /// A system service runs (again) as process `index`: `svcmgr` is its parent, so its
    /// `WAIT` learns when it ends (ADR-46).
    pub(crate) fn service_started(&mut self, which: crate::services::Which, index: usize) {
        if let Some(s) = self.services.iter_mut().find(|s| s.which == which) {
            s.index = Some(index);
            s.stopped = false;
            s.restarting = false;
        }
        if which != crate::services::Which::Svcmgr
            && let Some(p) = self.procs[index].as_mut()
        {
            p.parent = self.svcmgr;
        }
    }

    /// A system service ended. ADR-46: whether and when it starts again is
    /// `svcmgr`'s to say (`SVC_SET`); `init` keeps only what cannot wait for it: `devices` (the
    /// timer `svcmgr` sleeps on) and the drivers with an interrupt (`blk`, `nic`, `usb`) at
    /// once, `svcmgr` itself a second later, and the console's login while there is no `svcmgr`
    /// to ask. The drivers (ADR-48; `nic`, `usb`): `fs` waits for `blk`, and `svcmgr`
    /// may wait for `fs`; and on VirtualBox a device left with work unread holds its shared line
    /// up until a driver resets it, an interrupt loop that leaves a program such as `svcmgr` no
    /// CPU.
    fn service_ended(&mut self, which: crate::services::Which, code: i64) {
        use crate::services::Which;
        let Some(i) = self.services.iter().position(|s| s.which == which) else {
            return;
        };
        self.services[i].index = None;
        if self.manual {
            return; // svc restart starts it again itself
        }
        match which {
            Which::Devices => self.restart_service(which),
            // 1: it found no disk or card at start; svcmgr's backoff and limit then, not a loop.
            Which::Blk | Which::Nic(_) | Which::Usb if code != 1 => self.restart_service(which),
            // Its drivers' windows went with it: sysinit ends them, and they start again.
            Which::Dmaguard => self.restart_service(which),
            Which::Svcmgr => {
                log::warn!("svcmgr ended with {code}; starting it again in 1 s");
                // Its backoffs died with it: down again, for the next one to start them.
                for s in self.services.iter_mut().filter(|s| !s.restarts_pending) {
                    s.restarting &= s.index.is_some();
                }
                if self.devices.is_none() {
                    self.restart_service(which);
                } else {
                    self.svcmgr_due = Some(crate::counter() + crate::counter_hz());
                    self.set_timer();
                }
            }
            Which::Login if self.svcmgr.is_none() => self.restart_service(which),
            _ if self.svcmgr.is_none() => log::warn!(
                "{} ended with {code}; svcmgr is not running, it decides when it is back",
                self.services[i].name
            ),
            // Its parent, svcmgr, learns it from its WAIT.
            _ => {}
        }
    }

    pub fn restart_service(&mut self, which: crate::services::Which) {
        use crate::services::Which;
        let result = match which {
            Which::Login => self.start_leader(self.leader_args).map(drop),
            Which::Svcmgr => self.start_svcmgr(),
            Which::Net => {
                // Its image is on the disk: fs sends it (NET_IMAGE), which starts it. Until then
                // `svc list` (and svcmgr) see it starting, not down.
                if let Some(s) = self.services.iter_mut().find(|s| s.which == which) {
                    s.restarts_pending = true;
                    s.restarting = true;
                }
                self.want_net();
                return;
            }
            // ADR-54: the system servers are sysinit's to start (`SERVER_RUN`
            // counts the restart).
            _ => {
                self.restart_server(which);
                return;
            }
        };
        let s = self.services.iter_mut().find(|s| s.which == which).unwrap();
        match result {
            Ok(()) => {
                s.restarts += 1;
                log::warn!("{} started again ({} restarts)", s.name, s.restarts);
            }
            Err(e) => log::error!("cannot start {} again: {e:?}", s.name),
        }
    }

    /// Starts the service manager from its image (`fs` sent it, `SVCMGR_IMAGE`); it takes over
    /// the system services, and what the previous one left (its daemons).
    fn start_svcmgr(&mut self) -> Result<(), SpawnError> {
        let Some(image) = self.svcmgr_image.take() else {
            return Err(SpawnError::NoSuchProgram);
        };
        let limit = self
            .services
            .iter()
            .find(|s| s.which == crate::services::Which::Svcmgr)
            .map_or(SERVER_LIMIT, |s| (s.memory_kib as u64) << 10);
        let started = self.spawn_child(
            &image,
            "svcmgr",
            &["svcmgr"],
            None,
            PRIO_SVCMGR,
            None,
            false,
            (0, 0, 0),
            limit,
            Some(0),
            ipc::BADGE_DAEMON,
        );
        self.svcmgr_image = Some(image);
        let index = self.find(started?).expect("just started");
        self.svcmgr = Some(index);
        self.svcmgr_due = None;
        let services: Vec<usize> = self.services.iter().filter_map(|s| s.index).collect();
        let orphans = core::mem::take(&mut self.svcmgr_orphans);
        for i in services.into_iter().chain(orphans) {
            if let Some(p) = self.procs[i].as_mut() {
                p.parent = Some(index);
            }
        }
        self.service_started(crate::services::Which::Svcmgr, index);
        Ok(())
    }

    /// Asks `devices` to signal `init` at the earliest deadline: `svcmgr`'s start, a shared
    /// line held back.
    fn set_timer(&mut self) {
        let waits = self.waiters.iter().filter_map(|w| w.due);
        let Some(deadline) = self.svcmgr_due.into_iter().chain(waits).min() else {
            return;
        };
        if let Some(signal) = self.dev_signal.filter(|_| self.devices.is_some()) {
            dev_page().init_deadline.store(deadline, Ordering::Release);
            cap::<sel4::cap_type::Notification>(signal).signal();
        }
    }

    /// `init`'s notification fired (`devices` at `init_deadline`): what is due.
    fn timer_fired(&mut self) {
        let now = crate::counter();
        if self.svcmgr_due.is_some_and(|t| t <= now) {
            self.svcmgr_due = None;
            self.restart_service(crate::services::Which::Svcmgr);
        }
        let (late, rest): (Vec<Waiter>, Vec<Waiter>) = self
            .waiters
            .drain(..)
            .partition(|w| w.due.is_some_and(|t| t <= now));
        self.waiters = rest;
        for w in late {
            let (label, [value]) = Response::err(Status::TimedOut).encode();
            cap::<sel4::cap_type::Endpoint>(w.reply)
                .send_with_mrs(sel4::MessageInfo::new(label, 0, 0, 1), [value]);
            res::with(|r| r.free(w.reply)).expect("free reply object");
        }
        self.set_timer();
    }

    /// Process `j`'s handle at `slot` to endpoint `ep`, badged `badge` (again).
    fn handle(&self, j: usize, slot: usize, ep: Slot, badge: u64) -> Result<(), SpawnError> {
        let p = self.procs[j].as_ref().ok_or(SpawnError::NoSuchProgram)?;
        let s = slot_in(p.cnode, p.cnode_bits, slot);
        let _ = s.delete();
        s.mint(&abs(ep), CapRights::new(true, false, false, true), badge)
            .map_err(kernel)
    }

    /// Process `j`'s session frames `old` mapped again at its place in (restarted) `server`;
    /// with none, new ones (`size` bytes at `at` in `j`), when `fresh` gives them.
    fn rejoin(
        &self,
        j: usize,
        server: usize,
        old: &[Slot],
        fresh: Option<(usize, usize)>,
    ) -> Result<Vec<Slot>, SpawnError> {
        let vspace = self.procs[j].as_ref().unwrap().vspace;
        let server_vspace = cap(self.procs[server].as_ref().unwrap().vspace);
        let at = abi::SESSIONS + j * abi::SESSION_STRIDE;
        res::with(|r| -> Result<Vec<Slot>, SpawnError> {
            if let (true, Some((client_at, size))) = (old.is_empty(), fresh) {
                let (o, s) = (owner_of(j), owner_of(server));
                return Ok(share(
                    r,
                    o,
                    cap(vspace),
                    client_at,
                    s,
                    server_vspace,
                    at,
                    size,
                )?);
            }
            for (k, &frame) in old.iter().enumerate() {
                // The server's: freed when it ends. Charged to the client, each restart left
                // copies until the client ended (chaos-one dmaguard: init's CNode full).
                let copy = r.alloc_copy(owner_of(server))?;
                abs(copy)
                    .copy(&abs(frame), CapRights::all())
                    .map_err(kernel)?;
                vspace::map(
                    r,
                    owner_of(server),
                    server_vspace,
                    copy,
                    at + k * PAGE,
                    Rights::RW,
                )?;
            }
            Ok(old.to_vec())
        })
    }

    /// The processes with a session of `kind`s (their indexes).
    fn clients(&self, of: impl Fn(&Process) -> bool) -> Vec<usize> {
        (0..self.procs.len())
            .filter(|&j| self.procs[j].as_ref().is_some_and(&of))
            .collect()
    }

    /// After `ui` was started again: every process with a console gets handles to the new `ui`
    /// and its console session frames are shared with it.
    pub(crate) fn reconnect_ui(&mut self) -> Result<(), SpawnError> {
        let ui = self.ui.ok_or(SpawnError::NoSuchProgram)?;
        let ep = self.procs[ui].as_ref().unwrap().ep;
        for j in self.clients(|p| !p.ui_frames.is_empty()) {
            let p = self.procs[j].as_ref().unwrap();
            let who = (p.uid, p.tty, p.session);
            for (slot, h) in [
                (abi::CAP_STDIN, 0),
                (abi::CAP_STDOUT, 1),
                (abi::CAP_STDERR, 2),
            ] {
                self.handle(j, slot, ep, console_badge(j as u64, h, who))?;
            }
            self.rejoin(j, ui, &p.ui_frames.clone(), None)?;
        }
        for (tty, fg) in self.foreground.into_iter().enumerate() {
            self.set_foreground(tty, fg);
        }
        Ok(())
    }

    /// After `devices` was started again: every program and server using it gets a handle.
    pub(crate) fn reconnect_devices(&mut self) -> Result<(), SpawnError> {
        let devices = self.devices.ok_or(SpawnError::NoSuchProgram)?;
        let ep = self.procs[devices].as_ref().unwrap().ep;
        for j in self.clients(|p| {
            matches!(
                p.kind,
                Kind::Program | Kind::Fs | Kind::Net | Kind::Nic(_) | Kind::Blk | Kind::Usb
            )
        }) {
            let badge = self.procs[j].as_ref().unwrap().client_badge(j);
            self.handle(j, abi::CAP_DEVICES, ep, badge)?;
        }
        Ok(())
    }

    /// After `fs` was started again: every program (and `net`) gets a handle to the new `fs`
    /// (the uid goes with it, ADR-23), and its session frames are shared with it.
    pub(crate) fn reconnect_fs(&mut self) -> Result<(), SpawnError> {
        let fs = self.fs.ok_or(SpawnError::NoSuchProgram)?;
        let ep = self.procs[fs].as_ref().unwrap().ep;
        for j in self.clients(|p| matches!(p.kind, Kind::Program | Kind::Net)) {
            let p = self.procs[j].as_ref().unwrap();
            self.handle(j, abi::CAP_FS, ep, p.client_badge(j))?;
            self.rejoin(j, fs, &p.fs_frames.clone(), None)?;
        }
        Ok(())
    }

    /// Every program gets a handle to the (new) `net` and a session with it: the frames it had,
    /// or new ones.
    pub(crate) fn reconnect_net(&mut self) -> Result<(), SpawnError> {
        let net = self.net.ok_or(SpawnError::NoSuchProgram)?;
        let ep = self.procs[net].as_ref().unwrap().ep;
        for j in self.clients(|p| p.kind == Kind::Program) {
            let p = self.procs[j].as_ref().unwrap();
            self.handle(j, abi::CAP_NET, ep, p.client_badge(j))?;
            let old = p.net_frames.clone();
            let frames = self.rejoin(j, net, &old, Some((abi::SHM_NET, abi::SHM_NET_SIZE)))?;
            self.procs[j].as_mut().unwrap().net_frames = frames;
        }
        Ok(())
    }

    /// Program `j`'s handle to `usb` and its session with it (`USB_CONNECT`, again after a
    /// restart): the frames it had, or new ones.
    fn usb_session(&mut self, j: usize) -> Result<(), SpawnError> {
        let usb = self.usb.ok_or(SpawnError::NoSuchProgram)?;
        let ep = self.procs[usb].as_ref().unwrap().ep;
        let p = self.procs[j].as_ref().ok_or(SpawnError::NoSuchProgram)?;
        self.handle(j, abi::CAP_USB, ep, p.client_badge(j))?;
        let old = p.usb_frames.clone();
        let frames = self.rejoin(j, usb, &old, Some((abi::SHM_USB, abi::SHM_USB_SIZE)))?;
        self.procs[j].as_mut().unwrap().usb_frames = frames;
        Ok(())
    }

    /// The servers that signal programs' ready notifications, with their badge bits (ADR-30).
    fn ready_servers(&self) -> Vec<(usize, u64)> {
        use abi::poll::*;
        [
            (self.ui, FROM_UI),
            (self.devices, FROM_DEVICES),
            (self.fs, FROM_FS),
            (self.net, FROM_NET),
            (self.usb, FROM_USB),
        ]
        .into_iter()
        .filter_map(|(s, bit)| Some((s?, bit)))
        .filter(|&(s, _)| self.procs[s].is_some())
        .collect()
    }

    /// Gives server `server` a send cap to program `client`'s ready notification, at
    /// `READY_FIRST + client` in its CNode, badged `bit`.
    fn mint_ready(&self, server: usize, bit: u64, client: usize) {
        let (Some(s), Some(Some((ready, _)))) = (
            self.procs[server].as_ref(),
            self.procs[client].as_ref().map(|p| p.ready),
        ) else {
            return;
        };
        let slot = slot_in(s.cnode, S, abi::READY_FIRST + client);
        let _ = slot.delete();
        if slot
            .mint(&abs(ready), CapRights::new(false, false, false, true), bit)
            .is_err()
        {
            log::warn!(
                "pid {}: no ready cap in a server",
                self.procs[client].as_ref().unwrap().pid
            );
        }
    }

    /// Server `server` started again: it gets every program's ready cap, and every program is
    /// woken (`FROM_INIT`) to arm its handles again, since the old server forgot them.
    pub(crate) fn ready_restarted(&self, server: usize) {
        let Some(bit) = self
            .ready_servers()
            .into_iter()
            .find(|&(s, _)| s == server)
            .map(|(_, b)| b)
        else {
            return;
        };
        for j in 0..self.procs.len() {
            let Some(Some((_, mine))) = self.procs[j].as_ref().map(|p| p.ready) else {
                continue;
            };
            self.mint_ready(server, bit, j);
            cap::<sel4::cap_type::Notification>(mine).signal();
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
            let us = crate::counter() as u128 * 1_000_000 / crate::counter_hz() as u128;
            page.ended_at_us.store(us as u64, Ordering::Relaxed);
            page.ended[index / 64].fetch_or(bit, Ordering::Release);
            cap::<sel4::cap_type::Notification>(signal).signal();
        }
        if let Some(signal) = self.net_signal.filter(|_| self.net.is_some()) {
            net_page().ended[index / 64].fetch_or(bit, Ordering::Release);
            cap::<sel4::cap_type::Notification>(signal).signal();
        }
        if let Some(signal) = self.usb_signal.filter(|_| self.usb.is_some()) {
            hid_page().ended[index / 64].fetch_or(bit, Ordering::Release);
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
        self.spawn_child(
            DEMO,
            name,
            &strings,
            connect,
            priority as u8,
            None,
            focus,
            (0, 0, 0),
            PROCESS_LIMIT,
            None,
            0,
        )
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
        ids: (u32, u32, u32),
        limit: u64,
        tty: Option<u8>,
        marks: u64,
    ) -> Result<Pid, SpawnError> {
        let uid = ids.0;
        // `ipc::BADGE_SESSION` (on `ui`), `ipc::BADGE_DAEMON` (on every server).
        let session = marks & ipc::BADGE_SESSION != 0;
        let daemon = marks & ipc::BADGE_DAEMON;
        // Its terminal: the one asked for, else its parent's (ui checks who may use it).
        let tty = tty
            .or_else(|| parent.and_then(|i| self.procs[i].as_ref()).map(|p| p.tty))
            .unwrap_or(0)
            .min(abi::TTYS as u8 - 1);
        let connect = match connect {
            Some(pid) => Some(self.find(pid).ok_or(SpawnError::NoSuchProgram)?),
            None => None,
        };
        let servers = [self.ui, self.devices, self.fs, connect, self.net]
            .map(|i| i.and_then(|i| self.procs[i].as_ref().map(|p| (i, p.ep, p.vspace))));
        let (mut fs_frames, mut ui_frames, mut net_frames) = (Vec::new(), Vec::new(), Vec::new());
        let index = self.create(
            Kind::Program,
            image,
            name,
            strings,
            priority,
            parent,
            ids,
            limit,
            |r, p| {
                let owner = owner_of(p.index);
                let me = p.index as u64;
                // Its ready notification (ADR-30), and init's badged send cap to it.
                let ready = r.alloc(owner, ObjectBlueprint::Notification)?;
                p.copy(abi::CAP_READY, ready)?;
                let mine = r.alloc_copy(owner)?;
                abs(mine)
                    .mint(
                        &abs(ready),
                        CapRights::new(false, false, false, true),
                        abi::poll::FROM_INIT,
                    )
                    .map_err(kernel)?;
                p.ready = Some((ready, mine));
                if let Some((ui, ep, vspace)) = servers[0] {
                    ui_frames = console(r, p, ui, ep, vspace, (uid, tty, session))?;
                }
                if let Some((_, ep, _)) = servers[1] {
                    p.mint(
                        abi::CAP_DEVICES,
                        ep,
                        ipc::badge_with_uid(me, 0, uid as u64) | daemon,
                    )?;
                }
                if let Some((fs, ep, vspace)) = servers[2] {
                    p.mint(
                        abi::CAP_FS,
                        ep,
                        ipc::badge_with_uid(me, 0, uid as u64) | daemon,
                    )?;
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
                    p.mint(
                        abi::CAP_CONNECT,
                        ep,
                        ipc::badge_with_uid(me, 0, uid as u64) | daemon,
                    )?;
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
                if let Some((net, ep, vspace)) = servers[4] {
                    p.mint(
                        abi::CAP_NET,
                        ep,
                        ipc::badge_with_uid(me, 0, uid as u64) | daemon,
                    )?;
                    let at = abi::SESSIONS + p.index * abi::SESSION_STRIDE;
                    net_frames = share(
                        r,
                        owner,
                        p.vspace,
                        abi::SHM_NET,
                        owner_of(net),
                        cap(vspace),
                        at,
                        abi::SHM_NET_SIZE,
                    )?;
                }
                Ok(())
            },
        )?;
        for (server, bit) in self.ready_servers() {
            self.mint_ready(server, bit, index);
        }
        self.procs[index].as_mut().unwrap().net_frames = net_frames;
        self.procs[index].as_mut().unwrap().fs_frames = fs_frames;
        self.procs[index].as_mut().unwrap().ui_frames = ui_frames;
        self.procs[index].as_mut().unwrap().tty = tty;
        self.procs[index].as_mut().unwrap().session = session;
        self.procs[index].as_mut().unwrap().daemon = daemon != 0;
        // Its share of the programs' RAM: a daemon's is the larger (ADR-39).
        res::with(|r| {
            r.set_guarded(
                owner_of(index),
                Some(resource::Guard {
                    uid,
                    daemon: daemon != 0,
                }),
            )
        });
        if focus {
            self.set_foreground(tty as usize, Some(index));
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
        ids: (u32, u32, u32),
        limit: u64,
        extra: impl FnOnce(&mut Allocator<Sel4>, &mut Built) -> Result<(), SpawnError>,
    ) -> Result<usize, SpawnError> {
        let index = self
            .procs
            .iter()
            .position(Option::is_none)
            .ok_or(SpawnError::TooManyProcesses)?;
        let owner = owner_of(index);
        let pid = self.next_pid;
        res::with(|r| {
            r.set_limit(owner, limit);
            r.set_guarded(
                owner,
                (kind == Kind::Program).then_some(resource::Guard {
                    uid: ids.0,
                    daemon: false,
                }),
            );
        });
        let init_ep = self.ep;
        let bits = match kind {
            Kind::Program => abi::CNODE_BITS,
            Kind::Sysinit => abi::sysinit::CNODE_BITS,
            _ => abi::SERVER_CNODE_BITS,
        };
        let cpu = match kind {
            Kind::Program => None,
            _ => self.cpu_of(kind),
        };
        let built =
            build(owner, index, image, strings, priority, bits, init_ep, cpu).and_then(|mut b| {
                res::with(|r| -> Result<Built, SpawnError> {
                    b.mint(abi::CAP_INIT, init_ep, ipc::badge(index as u64, 0))?;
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
                        // Servers' reply objects (MCS): a copy each, init keeps the original.
                        for i in 0..abi::CAP_REPLY_COUNT {
                            b.replies[i] = r.alloc(owner, ObjectBlueprint::Reply)?;
                            b.copy(abi::CAP_REPLY_FIRST + i, b.replies[i])?;
                        }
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
            sc: b.sc,
            vspace: b.vspace_slot,
            ep: b.ep,
            cnode: b.cnode,
            cnode_bits: b.cnode_bits,
            ready: b.ready,
            ntfn: b.ntfn,
            replies: b.replies,
            uid: ids.0,
            gid: ids.1,
            ruid: ids.2,
            brk: abi::HEAP_BASE,
            priority,
            parent,
            ..Process::default()
        });
        if !self.hold {
            self.run(index);
        }
        Ok(index)
    }

    /// Starts process `index`'s thread (built by `create`), and notes it in the black box.
    pub(crate) fn run(&mut self, index: usize) {
        let p = self.procs[index].as_ref().unwrap();
        cap::<sel4::cap_type::Tcb>(p.tcb)
            .tcb_resume()
            .expect("start process");
        if self.dev_page.is_some()
            && let Some(slot) = dev_page().black_box.get(index)
        {
            let mut head = [0u8; 8];
            head.copy_from_slice(&p.name[..8]);
            let tcb = res::with(|r| r.paddr(p.tcb)).unwrap_or(0);
            slot[0].store(u64::from_le_bytes(head), Ordering::Relaxed);
            slot[1].store(p.pid, Ordering::Relaxed);
            slot[2].store(tcb, Ordering::Release);
        }
    }

    /// A system server built by `create` but not started: `run` starts it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_held(
        &mut self,
        kind: Kind,
        image: &[u8],
        name: &str,
        strings: &[&str],
        priority: u8,
        limit: u64,
        extra: impl FnOnce(&mut Allocator<Sel4>, &mut Built) -> Result<(), SpawnError>,
    ) -> Result<usize, SpawnError> {
        self.hold = true;
        let result = self.create(
            kind,
            image,
            name,
            strings,
            priority,
            None,
            (0, 0, 0),
            limit,
            extra,
        );
        self.hold = false;
        result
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

    /// `init::PASSIVE` from server `index` (ADR-50): its scheduling context is bound to its
    /// notification as well as its thread. The kernel takes it off the thread when the thread
    /// next waits on its endpoint (and lends it again for each signal), never while it runs:
    /// unbinding it here could catch the server running (a signal already pending makes its
    /// wait return at once) and stop it for good.
    fn make_passive(&mut self, index: usize) -> Result<(), ()> {
        let p = self.procs[index].as_mut().unwrap();
        // A program has no bound notification: one of its own, for its context to rest on.
        if p.ntfn.is_none() {
            let (owner, tcb) = (owner_of(index), p.tcb);
            let ntfn =
                res::with(|r| r.alloc(owner, ObjectBlueprint::Notification)).map_err(drop)?;
            cap::<sel4::cap_type::Tcb>(tcb)
                .tcb_bind_notification(cap(ntfn))
                .map_err(drop)?;
            p.ntfn = Some(ntfn);
        }
        let ntfn = p.ntfn.ok_or(())?;
        let sc = p.sc as sel4::Word;
        let r = sel4::with_ipc_buffer_mut(|b| {
            b.inner_mut().seL4_SchedContext_Bind(sc, ntfn as sel4::Word)
        });
        if r != 0 {
            log::error!("cannot make process {index} passive: error {r}");
            return Err(());
        }
        p.passive = true;
        Ok(())
    }

    /// A program is ending: a passive server running on its scheduling context (in the middle
    /// of its request) would stop for good once that context is freed. The one holding it, if
    /// any, gets its own (its notification's) until it waits again (ADR-50).
    fn rescue_servers(&self, sc: Slot) {
        // (`RESCUES` counts them, for the self-test.)
        for (j, q) in self.procs.iter().enumerate() {
            let Some(q) = q.as_ref().filter(|q| q.passive) else {
                continue;
            };
            let (tcb, own) = (q.tcb as sel4::Word, q.sc as sel4::Word);
            let r = sel4::with_ipc_buffer_mut(|b| {
                let b = b.inner_mut();
                // Fails unless this server holds it.
                match b.seL4_SchedContext_UnbindObject(sc as sel4::Word, tcb) {
                    0 => b.seL4_SchedContext_Bind(own, tcb),
                    e => e,
                }
            });
            if r == 0 {
                log::warn!("process {j} ran on an ending program's time: on its own now");
                RESCUES.fetch_add(1, Ordering::Relaxed);
                return;
            }
        }
    }

    /// Frees process `index`, wakes whoever waits for it, and keeps its exit code otherwise.
    pub(crate) fn end(&mut self, index: usize, code: i64) {
        if self.procs[index]
            .as_ref()
            .is_some_and(|p| p.kind == Kind::Program)
        {
            self.rescue_servers(self.procs[index].as_ref().unwrap().sc);
        }
        let p = self.procs[index].take().expect("live process");
        if self.dev_page.is_some() {
            let d = dev_page();
            if let Some(slot) = d.black_box.get(index) {
                slot[2].store(0, Ordering::Release);
            }
            let k = d.ended_next.fetch_add(1, Ordering::Relaxed) as usize % d.ended.len();
            let mut head = [0u8; 8];
            head.copy_from_slice(&p.name[..8]);
            d.ended[k][0].store(u64::from_le_bytes(head), Ordering::Relaxed);
            d.ended[k][1].store(p.pid, Ordering::Relaxed);
            d.ended[k][2].store(code as u64, Ordering::Release);
        }
        self.svcmgr_orphans.retain(|&i| i != index);
        // ADR-54: a server's devices, DMA memory and dmaguard window are sysinit's
        // (none of it goes with the server): sysinit stops and frees them once told below.
        if p.kind == Kind::Devices {
            self.take_back_controls(&p);
        }
        // A server's callers still bound to its reply objects (the request in progress, the
        // deferred ones) get `Closed`, before the objects go: deleted, they would leave those
        // callers blocked for good (ADR-47). Unbound ones ignore the send.
        {
            let (label, [value]) = Response::err(Status::Closed).encode();
            for &reply in p.replies.iter().filter(|&&r| r != 0) {
                cap::<sel4::cap_type::Endpoint>(reply)
                    .send_with_mrs(sel4::MessageInfo::new(label, 0, 0, 1), [value]);
            }
        }
        // Deleting the TCB stops the thread; the VSpace takes its ASID back with it. Its session
        // frames go too, so servers stop seeing them.
        res::with(|r| r.free_owner(owner_of(index))).expect("free process");
        // Its own pending WAITs: their reply objects (unbound when its TCB went).
        let (mine, rest): (Vec<Waiter>, Vec<Waiter>) =
            self.waiters.drain(..).partition(|w| w.caller == index);
        mine.iter()
            .for_each(|w| res::with(|r| r.free(w.reply)).expect("free reply object"));
        // Waiting for this one (its code), or for any child of theirs (its pid; the code stays
        // in `exited` for the WAIT that follows). Pid 0: replaced by `exec`, its program goes on.
        let (waiting, rest): (Vec<Waiter>, Vec<Waiter>) = rest.into_iter().partition(|w| {
            p.pid != 0
                && (w.target == p.pid
                    || (w.target == abi::init::ANY_CHILD && Some(w.caller) == p.parent))
        });
        self.waiters = rest;
        let mut woke = false;
        for w in waiting {
            let value = if w.target == p.pid {
                woke = true;
                code as u64
            } else {
                p.pid
            };
            let (label, [value]) = Response::ok(value).encode();
            // Sending on a saved reply cap delivers the reply and empties the slot.
            cap::<sel4::cap_type::Endpoint>(w.reply)
                .send_with_mrs(sel4::MessageInfo::new(label, 0, 0, 1), [value]);
            res::with(|r| r.free(w.reply)).expect("free reply object");
        }
        if !woke && p.pid != 0 {
            if self.exited.len() == EXITED_KEPT {
                self.exited.remove(0);
            }
            let parent = p
                .parent
                .and_then(|i| self.procs[i].as_ref())
                .map_or(0, |q| q.pid);
            self.exited.push((p.pid, code, parent));
        }
        let tty = p.tty as usize;
        if self.foreground[tty] == Some(index) {
            // Never to svcmgr (the parent of login, ADR-46): it reads no console.
            let back = p
                .parent
                .filter(|&i| self.procs[i].is_some() && Some(i) != self.svcmgr);
            self.set_foreground(tty, back);
        }
        if self.focused == Some(index) {
            self.focused = None;
        }
        use crate::services::Which;
        let which = match p.kind {
            Kind::Program if p.leader => Some(Which::Login),
            Kind::Program if Some(index) == self.svcmgr => {
                // what it ran waits for the next one, which takes it over.
                self.svcmgr = None;
                for (i, c) in self.procs.iter_mut().enumerate() {
                    if let Some(c) = c.as_mut()
                        && c.parent == Some(index)
                    {
                        c.parent = None;
                        self.svcmgr_orphans.push(i);
                    }
                }
                Some(Which::Svcmgr)
            }
            Kind::Program => None,
            Kind::Ui => Some(Which::Ui),
            Kind::Devices => Some(Which::Devices),
            Kind::Fs => Some(Which::Fs),
            Kind::Net => Some(Which::Net),
            Kind::Nic(i) => Some(Which::Nic(i)),
            Kind::Blk => Some(Which::Blk),
            Kind::Usb => Some(Which::Usb),
            Kind::Dmaguard => Some(Which::Dmaguard),
            Kind::Sysinit => None,
        };
        if self.quiet {
            // SERVER_DROP: never ran; sysinit knows.
        } else if p.kind == Kind::Sysinit {
            // shortcut: no second sysinit (its servers run on; nothing restarts them, drivers
            // get no new devices); restarting it needs its state kept (ADR-54).
            log::error!("sysinit ended with {code}; system servers will not start again");
            self.sysinit = None;
        } else if p.kind != Kind::Program {
            // Before `service_ended` asks for a new one: sysinit tidies up first.
            self.tell_sysinit(abi::sysinit::EVENT_ENDED, index, code);
        }
        match p.kind {
            Kind::Program => self.client_ended(index),
            Kind::Ui => self.ui = None,
            Kind::Devices => {
                self.devices = None;
                self.devices_ready = false;
            }
            Kind::Net => self.net = None,
            // ui keeps the events already in the page; the next usb finds the devices again.
            Kind::Usb => self.usb = None,
            Kind::Fs => self.fs = None,
            Kind::Nic(_) | Kind::Blk | Kind::Dmaguard | Kind::Sysinit => {}
        }
        if let Some(which) = which.filter(|_| !self.quiet) {
            self.service_ended(which, code);
        }
        // a program started by `exec` ended before saying it had its streams.
        self.exec_done(index);
    }

    /// earlier, `exec`: the new program (`pid`, just started) takes process `index`'s PID and
    /// children. `index` waits, never replied to, until the new one has redeemed the tokens of
    /// its standard streams (`fs` forgets the tokens of a process that ended): then it ends
    /// unseen (`exec_done`): no exit code, nobody woken, no console handed back.
    fn exec_replace(&mut self, index: usize, pid: Pid) {
        let new = self.find(pid).expect("just started");
        let old = self.procs[index].as_mut().unwrap();
        let own = core::mem::replace(&mut old.pid, 0);
        old.parent = None;
        old.replaced_by = Some(new);
        self.procs[new].as_mut().unwrap().pid = own;
        for c in self.procs.iter_mut().flatten() {
            if c.parent == Some(index) {
                c.parent = Some(new);
            }
        }
    }

    /// `EXEC_DONE` from `new` (or `new` ended): the process it replaced goes.
    fn exec_done(&mut self, new: usize) {
        if let Some(old) = (0..self.procs.len()).find(|&i| {
            self.procs[i]
                .as_ref()
                .is_some_and(|p| p.replaced_by == Some(new))
        }) {
            self.end(old, 0);
        }
    }

    /// Gives terminal `tty`'s input to process `index`: written to the page shared with `ui`,
    /// then a signal. Never blocks on `ui`.
    fn set_foreground(&mut self, tty: usize, index: Option<usize>) {
        self.foreground[tty] = index;
        if let Some(signal) = self.ui_signal {
            // SAFETY: mapped in start_servers; init and ui only touch it atomically.
            let page = unsafe { &*(INIT_UI_PAGE as *const abi::UiPage) };
            let value = index.map_or(u32::MAX, |i| i as u32);
            page.foreground[tty].store(value, Ordering::Release);
            cap::<sel4::cap_type::Notification>(signal).signal();
        }
    }

    /// `FOCUS`: process `index` (its window has the focus) runs one step above the other
    /// programs; the one before goes back to its own priority (ADR-14).
    fn focus(&mut self, index: usize) {
        let set = |p: &Process, prio: u8| {
            let _ =
                cap::<sel4::cap_type::Tcb>(p.tcb).tcb_set_priority(TCB.cap(), prio as sel4::Word);
        };
        if let Some(p) = self.focused.and_then(|i| self.procs[i].as_ref()) {
            set(p, p.priority);
        }
        self.focused = None;
        if let Some(p) = self
            .procs
            .get(index)
            .and_then(Option::as_ref)
            .filter(|p| p.kind == Kind::Program)
        {
            set(p, p.priority + 1);
            self.focused = Some(index);
        }
    }

    /// The resource owners of the processes alive now (leak checks leave them out).
    #[cfg(feature = "selftest")]
    pub fn live_owners(&self) -> Vec<Owner> {
        (0..self.procs.len())
            .filter(|&i| self.procs[i].is_some())
            .map(owner_of)
            .collect()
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
            if let Some(i) = self.exited.iter().position(|&(p, ..)| p == pid) {
                let (_, code, _) = self.exited.remove(i);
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
        let reply = cap::<sel4::cap_type::Reply>(self.reply);
        let (info, badge) = cap::<sel4::cap_type::Endpoint>(self.ep).recv(reply);
        if badge & abi::NOTIFY_BADGE != 0 {
            // init's own notification: its timer (devices, at DevPage::init_deadline).
            if badge & abi::NOTIFY_TIMER != 0 {
                self.timer_fired();
            }
            return;
        }
        if badge & abi::FAULT_BADGE != 0 {
            let index = (badge & !abi::FAULT_BADGE) as usize;
            let Some(p) = self.procs.get(index).and_then(Option::as_ref) else {
                return;
            };
            let (pid, name) = (p.pid, p.name());
            let fault = sel4::with_ipc_buffer(|b| sel4::Fault::new(b, &info));
            match fault {
                _ if !self.noisy.allow() => {}
                sel4::Fault::VmFault(f) => log::warn!(
                    "pid {pid} ({name}): {} at {:#x}, pc {:#x}, fsr {:#x}; killed",
                    if f.is_prefetch() {
                        "instruction fetch fault"
                    } else {
                        "data access fault"
                    },
                    f.addr(),
                    f.ip(),
                    f.fsr()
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
        // A shorter message leaves stale words (another caller's) in the registers read above.
        let request =
            Request::decode(info.label(), words).filter(|_| info.length() >= ipc::REQUEST_WORDS);
        let response = match request {
            Some(req) if req.op == Op::Control => match self.control(index, req) {
                Some(r) => r,
                None => return, // no reply now: deferred, or the caller ended
            },
            _ => Response::err(Status::BadRequest),
        };
        let (label, [value]) = response.encode();
        // Sending on the reply object answers the caller bound to it.
        cap::<sel4::cap_type::Endpoint>(self.reply)
            .send_with_mrs(sel4::MessageInfo::new(label, 0, 0, 1), [value]);
    }

    /// `init`'s services. `None`: do not reply now.
    fn control(&mut self, index: usize, req: Request) -> Option<Response> {
        let p = self.procs[index].as_ref()?;
        let server = p.kind != Kind::Program;
        Some(match req.handle {
            // ADR-54: sysinit's requests.
            abi::init::SERVER_NEW..=abi::init::SERVER_DROP if Some(index) == self.sysinit => {
                match self.sysinit_op(index, req.handle, req.offset, req.len) {
                    Ok(v) => Response::ok(v),
                    Err(e) => {
                        log::error!("sysinit: request {}: {e:?}", req.handle);
                        Response::err(e.status())
                    }
                }
            }
            abi::init::SURFACE if Some(index) == self.ui => {
                match self.surface(index, req.offset as usize, req.len as usize) {
                    Ok(()) => Response::ok(0),
                    Err(e) => {
                        log::warn!("surface for process {}: {e:?}", req.offset);
                        Response::err(e.status())
                    }
                }
            }
            abi::init::DEVICES_READY if Some(index) == self.devices => {
                self.devices_ready = true;
                answer(self.give_ui_devices().map(|()| 0))
            }
            // From `devices` (the power button), or `ui` (Shut down in the desktop's menu: whoever
            // sits at the screen may power off, as they may press the VM's power button).
            abi::init::POWER_BUTTON if Some(index) == self.devices || Some(index) == self.ui => {
                match self.fs_power {
                    Some(power) if self.fs.is_some() => {
                        cap::<sel4::cap_type::Notification>(power).signal();
                        Response::ok(0)
                    }
                    _ => Response::err(Status::NotFound),
                }
            }
            abi::init::NET_IMAGE if Some(index) == self.fs => {
                let len = req.offset as usize;
                let result = self.map_exec(index, len).and_then(|(copies, at)| {
                    // SAFETY: map_exec mapped `len` bytes of fs's buffer there until unmap_exec.
                    let image = unsafe { core::slice::from_raw_parts(at as *const u8, len) };
                    let r = if !is_net(image) {
                        log::error!("/sbin/net is not the net built with this system");
                        Err(SpawnError::NoSuchProgram)
                    } else if self.net.is_some()
                        || self.service_stopped(crate::services::Which::Net)
                    {
                        Ok(())
                    } else {
                        // sysinit starts it, from the copy kept here (SERVER_NEW).
                        self.net_image = Some(image.to_vec());
                        self.tell_sysinit(abi::sysinit::EVENT_NET_IMAGE, 0, 0);
                        Ok(())
                    };
                    unmap_exec(copies);
                    r
                });
                self.free_exec(index);
                match result {
                    Ok(()) => Response::ok(0),
                    Err(e) => {
                        log::error!("net: cannot start: {e:?}");
                        Response::err(e.status())
                    }
                }
            }
            abi::init::SHRINK => match self.shrink(index, req.offset as usize) {
                Ok(()) => Response::ok(0),
                Err(e) => Response::err(e),
            },
            abi::init::NICE => {
                let p = self.procs[index].as_mut().unwrap();
                p.priority = p.priority.saturating_sub(req.offset.min(255) as u8);
                let prio = p.priority + u8::from(self.focused == Some(index));
                let _ = cap::<sel4::cap_type::Tcb>(p.tcb)
                    .tcb_set_priority(TCB.cap(), prio as sel4::Word);
                Response::ok(prio as u64)
            }
            abi::init::SCRATCH => answer(self.scratch(index, req.offset as usize).map(|()| 0)),
            abi::init::CODE => answer(self.code(index, req.offset as usize).map(|()| 0)),
            abi::init::CODE_SEAL => match self.code_seal(index) {
                Ok(len) => Response::ok(len),
                Err((status, why)) => {
                    if self.noisy.allow() {
                        log::warn!("process {index}: compiled code refused: {why}");
                    }
                    Response::err(status)
                }
            },
            abi::init::AOT_KEYS if Some(index) == self.fs => {
                let len = (req.len as usize).min(PAGE);
                // SAFETY: fs's session page, which init maps for every process.
                let text = unsafe { core::slice::from_raw_parts(session(index), len) };
                let mut keys = [[0u8; 32]; 16];
                let n = core::str::from_utf8(text).map_or(0, |t| aotfile::parse_keys(t, &mut keys));
                self.aot_keys = keys[..n].to_vec();
                log::info!("/etc/aot-keys: {n} trusted keys for compiled modules");
                Response::ok(n as u64)
            }
            abi::init::EXEC_BUFFER => match self.exec_buffer(index, req.offset as usize) {
                Ok(()) => Response::ok(0),
                Err(e) => {
                    if self.noisy.allow() {
                        log::warn!(
                            "process {index}: EXEC buffer of {} bytes: {e:?}",
                            req.offset
                        );
                    }
                    Response::err(e.status())
                }
            },
            abi::init::LEADER_IMAGE if Some(index) == self.fs => {
                let image = self.with_exec(index, req.offset as usize, |image| {
                    is_login(image).then(|| image.to_vec())
                });
                match image {
                    Ok(Some(image)) => {
                        self.leader_image = Some(image);
                        Response::ok(0)
                    }
                    Ok(None) => {
                        log::error!("/bin/login is not the login built with this system");
                        Response::err(Status::NotPermitted)
                    }
                    Err(e) => Response::err(e.status()),
                }
            }
            abi::init::GETPID => Response::ok(p.pid),
            // ADR-50.
            // Programs that serve (`server::run_passive`) too.
            abi::init::PASSIVE
                if matches!(
                    p.kind,
                    Kind::Ui | Kind::Fs | Kind::Net | Kind::Usb | Kind::Dmaguard | Kind::Program
                ) =>
            {
                match self.make_passive(index) {
                    Ok(()) => Response::ok(0),
                    Err(()) => Response::err(Status::NotPermitted),
                }
            }
            // ADR-49: USB pipes, for root's programs.
            abi::init::USB_CONNECT if p.kind == Kind::Program => {
                if p.uid != 0 {
                    Response::err(Status::NotPermitted)
                } else if !p.usb_frames.is_empty() {
                    Response::ok(0)
                } else {
                    answer(self.usb_session(index).map(|()| 0))
                }
            }
            abi::init::GETUID => Response::ok(abi::ids(p.uid, p.gid, p.ruid)),
            abi::init::SVC_LIST => {
                let records: Vec<abi::ServiceInfo> = self
                    .services
                    .iter()
                    .filter(|s| s.present)
                    .map(|s| {
                        let mut name = [0u8; 16];
                        name[..s.name.len()].copy_from_slice(s.name.as_bytes());
                        let pid = s
                            .index
                            .and_then(|i| self.procs[i].as_ref())
                            .map_or(0, |p| p.pid);
                        abi::ServiceInfo {
                            name,
                            state: match (s.index, s.restarting, s.stopped) {
                                (Some(_), _, _) => 0,
                                (None, true, _) => 1,
                                (None, false, true) => 2,
                                _ => 3,
                            },
                            restarts: s.restarts,
                            pid,
                            memory_kib: s.memory_kib,
                        }
                    })
                    .collect();
                for (n, rec) in records.iter().enumerate() {
                    // SAFETY: the caller's session page; a few records of 40 bytes fit in it.
                    unsafe {
                        session(index)
                            .cast::<abi::ServiceInfo>()
                            .add(n)
                            .write_unaligned(*rec)
                    };
                }
                Response::ok(records.len() as u64)
            }
            abi::init::SVC_RESTART if p.uid != 0 => Response::err(Status::NotPermitted),
            abi::init::SVC_RESTART => {
                match self.service_at(req.offset).map(|i| &self.services[i]) {
                    Some(s) => {
                        let (which, running) = (s.which, s.index);
                        log::info!("svc: restarting {} (asked by pid {})", s.name, p.pid);
                        if let Some(i) = running {
                            // Not a crash: svcmgr, its parent, is not told (ADR-46).
                            if let Some(p) = self.procs[i].as_mut() {
                                p.parent = None;
                            }
                            self.manual = true;
                            self.end(i, abi::init::KILLED);
                            self.manual = false;
                        }
                        if let Some(s) = self.services.iter_mut().find(|s| s.which == which) {
                            s.stopped = false;
                            s.restarting = false;
                        }
                        self.restart_service(which);
                        // None if the caller was the service itself.
                        self.procs[index].as_ref()?;
                        Response::ok(0)
                    }
                    None => Response::err(Status::NotFound),
                }
            }
            // ADR-46: svcmgr's decisions on a system service (its position in
            // `svc list`): start it now, or mark it as starting again later or stopped.
            abi::init::SVC_SET if Some(index) == self.svcmgr => {
                let at = self.service_at(req.offset);
                match at.map(|i| (self.services[i].which, self.services[i].index)) {
                    None => Response::err(Status::NotFound),
                    // Running: started again already (`devices`, the drivers: by `init`, at once), so
                    // svcmgr's later decision about the one that ended does not apply.
                    Some((_, Some(_))) => Response::ok(0),
                    Some((which, _)) => {
                        let s = &mut self.services[at.unwrap()];
                        match req.len {
                            abi::init::SVC_START => {
                                (s.restarting, s.stopped) = (false, false);
                                self.restart_service(which);
                            }
                            abi::init::SVC_LATER => s.restarting = true,
                            _ => (s.restarting, s.stopped) = (false, true),
                        }
                        Response::ok(0)
                    }
                }
            }
            abi::init::REPLIES => {
                let p = self.procs[index].as_mut().unwrap();
                let owner = owner_of(index);
                for i in 0..abi::CAP_REPLY_COUNT {
                    if p.replies[i] != 0 {
                        continue;
                    }
                    let Ok(reply) = res::with(|r| r.alloc(owner, ObjectBlueprint::Reply)) else {
                        return Some(Response::err(Status::NoMemory));
                    };
                    p.replies[i] = reply;
                    let to = slot_in(p.cnode, p.cnode_bits, abi::CAP_REPLY_FIRST + i);
                    if to.copy(&abs(reply), CapRights::all()).is_err() {
                        return Some(Response::err(Status::BadRequest));
                    }
                }
                Response::ok(0)
            }
            abi::init::SVCMGR_IMAGE if Some(index) == self.fs => {
                let image = self.with_exec(index, req.offset as usize, |image| {
                    is_svcmgr(image).then(|| image.to_vec())
                });
                match image {
                    Ok(Some(image)) => {
                        self.svcmgr_image = Some(image);
                        self.first_svcmgr();
                        Response::ok(0)
                    }
                    Ok(None) => {
                        log::error!("/sbin/svcmgr is not the svcmgr built with this system");
                        Response::err(Status::NotPermitted)
                    }
                    Err(e) => Response::err(e.status()),
                }
            }
            abi::init::SERVICES if Some(index) == self.fs => {
                let len = (req.len as usize).min(PAGE);
                // SAFETY: fs's session page, which init maps for every process.
                let text = unsafe { core::slice::from_raw_parts(session(index), len) };
                match core::str::from_utf8(text)
                    .map_err(|_| String::from("not UTF-8"))
                    .and_then(|t| crate::services::apply(&mut self.services, t, false))
                {
                    Ok(()) => Response::ok(0),
                    Err(e) => {
                        log::error!("/etc/services: {e}; ignored");
                        Response::err(Status::BadRequest)
                    }
                }
            }
            abi::init::PS => Response::ok(self.ps(index)),
            abi::init::MEMINFO => {
                let (free, reserved, slots, pieces) = res::with(|r| {
                    (
                        r.ram_free(),
                        r.reserved_ram(),
                        r.slots_free(),
                        r.slots_in_pieces(),
                    )
                });
                let info = abi::MemInfo {
                    total: self.total_ram,
                    free,
                    programs_free: free.saturating_sub(reserved),
                    slots_free: slots as u64,
                    small_fallbacks: SMALL_FALLBACKS.load(core::sync::atomic::Ordering::Relaxed),
                    slots_in_pieces: pieces as u64,
                };
                // SAFETY: the caller's session page, mapped in init at spawn; MemInfo is plain data.
                unsafe { session(index).cast::<abi::MemInfo>().write_unaligned(info) };
                Response::ok(0)
            }
            abi::init::INTERRUPT if Some(index) == self.ui => {
                let tty = (req.offset as usize).min(abi::TTYS - 1);
                if let Some(fg) = self.foreground[tty]
                    && self.procs[fg]
                        .as_ref()
                        .is_some_and(|p| p.kind == Kind::Program && !p.leader)
                {
                    self.end(fg, abi::init::KILLED);
                }
                Response::ok(0)
            }
            abi::init::FOCUS if Some(index) == self.ui => {
                self.focus(req.offset as usize);
                Response::ok(0)
            }
            abi::init::END if Some(index) == self.ui => {
                let target = req.offset as usize;
                match self.procs.get(target).and_then(Option::as_ref) {
                    Some(p) if p.kind == Kind::Program && !p.leader => {
                        self.end(target, abi::init::KILLED);
                        Response::ok(0)
                    }
                    _ => Response::err(Status::NotPermitted),
                }
            }
            abi::init::EXIT => {
                self.end(index, req.offset as i64);
                return None;
            }
            abi::init::EXEC_DONE => {
                self.exec_done(index);
                Response::ok(0)
            }
            // ADR-51, test builds: the "bad driver", sysinit's.
            #[cfg(feature = "selftest")]
            abi::init::DMA_TEST if p.uid == 0 => {
                self.dma_test(req.offset);
                Response::ok(0)
            }
            #[cfg(feature = "selftest")]
            abi::init::DMA_CHECK if p.uid == 0 => Response::ok(self.dma_check()),
            // ADR-60, test builds: init hangs; the watchdog must reset the machine.
            #[cfg(feature = "selftest")]
            abi::init::HANG if p.uid == 0 => loop {
                core::hint::spin_loop();
            },
            abi::init::GROW => match self.grow(index, req.offset as usize) {
                0 => Response::err(Status::NoMemory),
                start => Response::ok(start as u64),
            },
            // ADR-51, test builds: the "bad driver".
            // A process may end its own user's programs; root, any program.
            abi::init::KILL => match self.find(req.offset) {
                Some(i)
                    if self.procs[i].as_ref().is_some_and(|t| {
                        // Test builds (every service, for `chaos`):
                        // root may also end a service or driver, as a crash.
                        let driver =
                            cfg!(feature = "selftest") && p.uid == 0 && t.kind != Kind::Program;
                        // sysinit ends a driver dmaguard refused, or its guarded
                        // drivers when dmaguard ended.
                        let by_sysinit = Some(index) == self.sysinit && t.kind != Kind::Program;
                        driver
                            || by_sysinit
                            || t.kind == Kind::Program && (p.uid == 0 || t.uid == p.uid)
                    }) =>
                {
                    self.end(i, abi::init::KILLED);
                    Response::ok(0)
                }
                _ => Response::err(Status::NotFound),
            },
            abi::init::WAIT => {
                let target = req.offset;
                let me = p.pid;
                let child_alive = || self.procs.iter().flatten().any(|q| q.parent == Some(index));
                if target == abi::init::ANY_CHILD {
                    if let Some(&(pid, ..)) = self.exited.iter().find(|e| e.2 == me) {
                        return Some(Response::ok(pid));
                    }
                    if !child_alive() {
                        return Some(Response::err(Status::NotFound));
                    }
                }
                if let Some(i) = self.exited.iter().position(|&(p, ..)| p == target) {
                    Response::ok(self.exited.remove(i).1 as u64)
                } else if target == abi::init::ANY_CHILD || self.find(target).is_some() {
                    // The caller stays bound to init's reply object; init takes another one.
                    let Ok(fresh) = res::with(|r| r.alloc(ROOT, ObjectBlueprint::Reply)) else {
                        return Some(Response::err(Status::NoMemory));
                    };
                    let reply = core::mem::replace(&mut self.reply, fresh);
                    let due = (target == abi::init::ANY_CHILD && req.len != 0).then(|| {
                        let ticks = req.len.saturating_mul(crate::counter_hz()) / 1_000_000;
                        crate::counter().saturating_add(ticks)
                    });
                    self.waiters.push(Waiter {
                        target,
                        caller: index,
                        reply,
                        due,
                    });
                    if due.is_some() {
                        self.set_timer();
                    }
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
                // Children run at their parent's priority, at most a program's: `svcmgr`'s
                // daemons do not inherit its place above `ui`.
                let prio = p.priority.min(Priority::Focus as u8);
                // Children run as their parent; a root process may choose another user.
                let pick = |asked: u32, own: u32| if asked == u32::MAX { own } else { asked };
                let mut ids = (pick(h.uid, p.uid), pick(h.gid, p.gid), p.uid);
                let exec = h.exec != 0;
                if (p.uid != 0
                    && (ids.0 != p.uid || ids.1 != p.gid || h.session != 0 || h.daemon != 0))
                    || (exec && (server || p.leader))
                {
                    self.free_exec(index);
                    return Some(Response::err(Status::NotPermitted));
                }
                // `exec` keeps the caller's place: its parent, terminal, user (who
                // started it too) and marks; the console if it has it.
                let (mut parent, mut tty) = (Some(index), h.tty);
                let mut marks = if h.session != 0 {
                    ipc::BADGE_SESSION
                } else {
                    0
                } | if h.daemon != 0 { ipc::BADGE_DAEMON } else { 0 };
                let mut focus = h.focus != 0;
                if exec {
                    (parent, tty, ids.2) = (p.parent, p.tty as u32, p.ruid);
                    marks |= if p.session { ipc::BADGE_SESSION } else { 0 }
                        | if p.daemon { ipc::BADGE_DAEMON } else { 0 };
                    focus &= self.foreground.contains(&Some(index));
                }
                let result = self
                    .map_exec(index, req.offset as usize)
                    .and_then(|(copies, at)| {
                        // SAFETY: map_exec mapped `req.offset` bytes of the caller's buffer there,
                        // read-only, until unmap_exec below.
                        let image = unsafe {
                            core::slice::from_raw_parts(at as *const u8, req.offset as usize)
                        };
                        // The system's /bin/login (also sudo, passwd, ...) runs as root and
                        // remembers who started it (ADR-23).
                        let ids = if is_login(image) { (0, 0, ids.2) } else { ids };
                        let r = self.spawn_child(
                            image,
                            name,
                            &strings,
                            None,
                            prio,
                            parent,
                            focus,
                            ids,
                            PROCESS_LIMIT,
                            (tty != u32::MAX).then_some(tty.min(255) as u8),
                            marks,
                        );
                        unmap_exec(copies);
                        r
                    });
                self.free_exec(index);
                match result {
                    Ok(pid) if exec => {
                        self.exec_replace(index, pid);
                        return None;
                    }
                    Ok(pid) => Response::ok(pid),
                    Err(e) => {
                        if self.noisy.allow() {
                            log::warn!("spawn {name}: {e:?}");
                        }
                        Response::err(e.status())
                    }
                }
            }
            _ => Response::err(Status::BadRequest),
        })
    }

    /// `SURFACE`: `len` bytes for program `client`, charged to it, mapped in it and in `ui`
    /// (whole 2 MiB pieces as large pages). Its previous surface memory is freed first.
    fn surface(&mut self, ui: usize, client: usize, len: usize) -> Result<(), SpawnError> {
        let base = abi::surface_offset(len);
        if base + len > abi::SURFACE_MAX {
            return Err(SpawnError::TooManyArgs);
        }
        let (ui_ep, ui_vspace) = self.procs[ui]
            .as_ref()
            .map(|u| (u.ep, cap(u.vspace)))
            .unwrap();
        let Some(p) = self
            .procs
            .get_mut(client)
            .and_then(Option::as_mut)
            .filter(|p| p.kind == Kind::Program)
        else {
            return Err(SpawnError::NoSuchProgram);
        };
        let (owner, vspace) = (owner_of(client), cap(p.vspace));
        let old = core::mem::take(&mut p.display);
        res::with(|r| old.iter().try_for_each(|&s| r.free(s))).expect("free surface");
        // Past 1 MiB, whole 2 MiB large pages (at `surface_offset`, apart from small surfaces'
        // page tables): two CSlots each instead of two a 4 KiB page (a 760 x 520 window took
        // about 770 of init's 16,384; the fourth window found none). At most 1 MiB
        // more RAM a window.
        let len = if len > LARGE / 2 {
            len.next_multiple_of(LARGE)
        } else {
            len.next_multiple_of(PAGE)
        };
        let mut slots = Vec::with_capacity(2 * len / PAGE);
        let at = abi::SURFACES + client * abi::SURFACE_MAX + base;
        let result = res::with(|r| -> Result<(), SpawnError> {
            let mut off = 0;
            while off < len {
                let large = off % LARGE == 0 && len - off >= LARGE;
                let frame = map_new(
                    r,
                    owner,
                    vspace,
                    abi::SURFACE + base + off,
                    Rights::RW,
                    large,
                )?;
                slots.push(frame);
                let copy = r.alloc_copy(owner)?;
                slots.push(copy);
                abs(copy)
                    .copy(&abs(frame), CapRights::all())
                    .map_err(kernel)?;
                vspace::map(r, owner_of(ui), ui_vspace, copy, at + off, Rights::RW)?;
                off += if large { LARGE } else { PAGE };
            }
            Ok(())
        });
        if result.is_err() {
            res::with(|r| slots.iter().rev().try_for_each(|&s| r.free(s))).expect("free");
            slots.clear();
        }
        let p = self.procs[client].as_mut().unwrap();
        p.display = slots;
        result?;
        // The surface's handle: ui, handle 3 of the client.
        let slot = slot_in(p.cnode, p.cnode_bits, abi::CAP_SURFACE);
        let _ = slot.delete();
        slot.mint(
            &abs(ui_ep),
            CapRights::new(true, false, false, true),
            ipc::badge(client as u64, abi::ui::SURFACE_HANDLE),
        )
        .map_err(kernel)
    }

    /// `EXEC_BUFFER`: `len` bytes of fresh memory at `abi::exec_at(len)` in the caller,
    /// replacing a previous buffer. The caller reads a program's image into it, then calls
    /// `SPAWN`.
    fn exec_buffer(&mut self, index: usize, len: usize) -> Result<(), SpawnError> {
        if len == 0 || len > abi::EXEC_MAX {
            return Err(SpawnError::TooManyArgs);
        }
        self.free_exec(index);
        let p = self.procs[index].as_ref().unwrap();
        let (owner, vspace) = (owner_of(index), p.vspace);
        let (mut frames, mut piece) = (Vec::new(), None);
        let large = abi::exec_at(len) == abi::EXEC_LARGE;
        let mapped = res::with(|r| -> Result<(), SpawnError> {
            // `/bin/wasm` with SIMD (1.3 MB) took 323 frames, each mapped here and in
            // init: 2 ms of its start. The same memory as the one piece below.
            if large {
                for off in (0..len).step_by(LARGE) {
                    frames.push(map_new(
                        r,
                        owner,
                        cap(vspace),
                        abi::EXEC_LARGE + off,
                        Rights::RW,
                        true,
                    )?);
                }
                return Ok(());
            }
            let pages = len.div_ceil(PAGE);
            if pages >= ONE_PIECE_PAGES {
                frames = frames_in_one_piece(r, owner, pages, false)?;
                piece = Some(frames.remove(0));
                for (k, &frame) in frames.iter().enumerate() {
                    vspace::map(
                        r,
                        owner,
                        cap(vspace),
                        frame,
                        abi::EXEC + k * PAGE,
                        Rights::RW,
                    )?;
                }
                return Ok(());
            }
            for off in (0..len).step_by(PAGE) {
                frames.push(map_new(
                    r,
                    owner,
                    cap(vspace),
                    abi::EXEC + off,
                    Rights::RW,
                    false,
                )?);
            }
            Ok(())
        });
        self.procs[index].as_mut().unwrap().exec_frames = frames;
        self.procs[index].as_mut().unwrap().exec_piece = piece;
        self.procs[index].as_mut().unwrap().exec_large = large;
        if mapped.is_err() {
            self.free_exec(index);
        }
        mapped
    }

    /// `SCRATCH`: frees process `index`'s scratch memory, then maps `len` bytes of fresh memory
    /// at `SCRATCH` (whole 2 MiB pieces as large pages: one CSlot each).
    fn scratch(&mut self, index: usize, len: usize) -> Result<(), SpawnError> {
        if len > abi::SCRATCH_MAX {
            return Err(SpawnError::TooManyArgs);
        }
        let p = self.procs[index].as_mut().unwrap();
        let old = core::mem::take(&mut p.scratch_frames);
        res::with(|r| old.iter().try_for_each(|&f| r.free(f))).expect("free scratch memory");
        let (owner, vspace) = (owner_of(index), p.vspace);
        let len = len.next_multiple_of(PAGE);
        let mut frames = Vec::new();
        let mut off = 0;
        let mapped = res::with(|r| -> Result<(), SpawnError> {
            while off < len {
                let large = off % LARGE == 0 && len - off >= LARGE;
                frames.push(map_new(
                    r,
                    owner,
                    cap(vspace),
                    abi::SCRATCH + off,
                    Rights::RW,
                    large,
                )?);
                off += if large { LARGE } else { PAGE };
            }
            Ok(())
        });
        if mapped.is_err() {
            res::with(|r| frames.drain(..).try_for_each(|f| r.free(f))).expect("free scratch");
        }
        self.procs[index].as_mut().unwrap().scratch_frames = frames;
        mapped
    }

    /// `CODE` (ADR-42): frees process `index`'s code region, then maps `len` bytes of fresh,
    /// read-write memory at `CODE`, as `scratch` does at `SCRATCH`.
    fn code(&mut self, index: usize, len: usize) -> Result<(), SpawnError> {
        if len > abi::CODE_MAX {
            return Err(SpawnError::TooManyArgs);
        }
        let p = self.procs[index].as_mut().unwrap();
        let old = core::mem::take(&mut p.code_frames);
        p.code_sealed = false;
        res::with(|r| old.iter().try_for_each(|&(f, _)| r.free(f))).expect("free code region");
        let (owner, vspace) = (owner_of(index), p.vspace);
        let len = len.next_multiple_of(PAGE);
        let mut frames = Vec::new();
        let mut off = 0;
        let mapped = res::with(|r| -> Result<(), SpawnError> {
            while off < len {
                let large = off % LARGE == 0 && len - off >= LARGE;
                let f = map_new(r, owner, cap(vspace), abi::CODE + off, Rights::RW, large)?;
                frames.push((f, large));
                off += if large { LARGE } else { PAGE };
            }
            Ok(())
        });
        if mapped.is_err() {
            res::with(|r| frames.drain(..).try_for_each(|(f, _)| r.free(f))).expect("free code");
        }
        self.procs[index].as_mut().unwrap().code_frames = frames;
        mapped
    }

    /// `CODE_SEAL` (ADR-42): takes process `index`'s code region out of its address space, reads
    /// it one frame at a time through `init`'s own read-only mapping, and checks it is an `.aot`
    /// file signed by a trusted key with every other byte zero. Then maps the same frames back:
    /// read-only and executable if it is, read-write as before if not. Out of the process while
    /// checked, so no other thread of it can change a byte after the check. Returns the
    /// compiled module's length.
    fn code_seal(&mut self, index: usize) -> Result<u64, (Status, &'static str)> {
        let p = self.procs[index].as_ref().unwrap();
        if p.code_sealed {
            return Err((Status::BadRequest, "already sealed"));
        }
        if p.code_frames.is_empty() {
            return Err((Status::BadRequest, "no code region"));
        }
        let (frames, owner, vspace) = (p.code_frames.clone(), owner_of(index), p.vspace);
        for &(f, _) in &frames {
            cap::<sel4::cap_type::UnspecifiedPage>(f)
                .frame_unmap()
                .expect("unmap a code frame");
        }
        let checked = check_code(&frames, &self.aot_keys);
        let rights = if checked.is_ok() {
            Rights::RX
        } else {
            Rights::RW
        };
        // The page tables are there already (the frames were mapped at these addresses), so
        // mapping again allocates nothing and cannot run out of memory.
        res::with(|r| -> Result<(), ResError> {
            let mut off = 0;
            for &(f, large) in &frames {
                let size = if large { LARGE } else { PAGE };
                vspace::map(r, owner, cap(vspace), f, abi::CODE + off, rights)?;
                if checked.is_ok() {
                    match sel4::with_ipc_buffer_mut(|b| {
                        b.inner_mut()
                            .seL4_ARM_Page_Unify_Instruction(cptr(f).bits(), 0, size as _)
                    }) {
                        0 => {}
                        e => return Err(ResError::Kernel(e)),
                    }
                }
                off += size;
            }
            Ok(())
        })
        .expect("map a code region back");
        let len = checked?;
        self.procs[index].as_mut().unwrap().code_sealed = true;
        Ok(len)
    }

    /// Frees process `index`'s `EXEC` buffer (unmapping it from the process).
    fn free_exec(&mut self, index: usize) {
        if let Some(p) = self.procs[index].as_mut() {
            let frames = core::mem::take(&mut p.exec_frames);
            let piece = p.exec_piece.take();
            res::with(|r| frames.iter().chain(&piece).try_for_each(|&f| r.free(f)))
                .expect("free EXEC buffer");
        }
    }

    /// Maps the first `len` bytes of process `index`'s `EXEC` buffer in `init`, read-only.
    /// Returns the cap copies to give to `unmap_exec`, and where the bytes are.
    fn map_exec(&self, index: usize, len: usize) -> Result<(Vec<Slot>, usize), SpawnError> {
        let p = self.procs[index].as_ref().unwrap();
        let (step, at) = if p.exec_large {
            (LARGE, INIT_EXEC_LARGE)
        } else {
            (PAGE, INIT_EXEC)
        };
        let frames = &p.exec_frames;
        if len == 0 || len > frames.len() * step {
            return Err(SpawnError::TooManyArgs);
        }
        let mut copies = Vec::new();
        let mapped = res::with(|r| -> Result<(), SpawnError> {
            for (i, &f) in frames.iter().take(len.div_ceil(step)).enumerate() {
                let copy = r.alloc_copy(ROOT)?;
                copies.push(copy);
                abs(copy).copy(&abs(f), CapRights::all()).map_err(kernel)?;
                vspace::map(r, ROOT, VSPACE.cap(), copy, at + i * step, Rights::R)?;
            }
            Ok(())
        });
        match mapped {
            Ok(()) => Ok((copies, at)),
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
        let result = self.map_exec(index, len).map(|(copies, at)| {
            // SAFETY: mapped by map_exec until unmap_exec.
            let out = f(unsafe { core::slice::from_raw_parts(at as *const u8, len) });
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
            // one replaced by `exec`, about to go (`exec_done`), is not shown.
            let Some(p) = p.as_ref().filter(|p| p.replaced_by.is_none()) else {
                continue;
            };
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
            let parent = p
                .parent
                .and_then(|j| self.procs[j].as_ref())
                .map_or(0, |q| q.pid);
            let info = abi::ProcInfo {
                pid: p.pid,
                ram,
                state,
                name: p.name,
                uid: p.uid,
                index: i as u32,
                parent,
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
    /// A 2 MiB piece with no free 2 MiB block left (fragmentation) gets 4 KiB pages instead,
    /// counted in `SMALL_FALLBACKS`.
    fn grow(&mut self, index: usize, bytes: usize) -> usize {
        let owner = owner_of(index);
        let Some(p) = self.procs[index].as_mut() else {
            return 0;
        };
        let len = bytes.div_ceil(PAGE) * PAGE;
        // A large request starts at the next 2 MiB boundary, so it is nearly all large pages;
        // libos asks for amounts that end on one, so the heap stays contiguous past its first
        // 2 MiB (heap.rs).
        let start = if len >= LARGE {
            p.brk.next_multiple_of(LARGE)
        } else {
            p.brk
        };
        if len == 0 || start + len > abi::HEAP_BASE + abi::HEAP_MAX {
            return 0;
        }
        let vspace = cap(p.vspace);
        let end = start + len;
        let mut frames = Vec::new();
        let mut page = start;
        // Up to here, small pages only: a 2 MiB piece that once held small pages keeps their page
        // table after a SHRINK, and a large page cannot go there (DeleteFirst).
        let mut small_until = 0;
        let mut fell_back = 0;
        while page < end {
            // Whole 2 MiB pieces of the request get one large page each: one CSlot of init's
            // fixed CNode instead of 512 (an 8 MiB Argon2 heap took 2,048).
            let large = page % LARGE == 0 && end - page >= LARGE && page >= small_until;
            match res::with(|r| map_new(r, owner, vspace, page, Rights::RW, large)) {
                Ok(frame) => frames.push((page, frame)),
                Err(ResError::Kernel(e)) if large && e == sel4::Error::DeleteFirst as u32 => {
                    small_until = page + LARGE;
                    continue;
                }
                Err(ResError::OutOfMemory) if large => {
                    // The small pages are refused too if RAM itself is short: all or nothing.
                    fell_back += 1;
                    small_until = page + LARGE;
                    continue;
                }
                Err(_) => {
                    // All or nothing: give back what this request already got.
                    res::with(|r| frames.iter().try_for_each(|&(_, f)| r.free(f))).expect("free");
                    return 0;
                }
            }
            page += if large { LARGE } else { PAGE };
        }
        p.brk = end;
        p.heap.extend(frames);
        SMALL_FALLBACKS.fetch_add(fell_back, core::sync::atomic::Ordering::Relaxed);
        start
    }

    /// `SHRINK`: the heap of process `index` ends at `end` now; its frames above go back to the
    /// pool (deleting a frame's cap unmaps it). `end`: on a 2 MiB boundary, past the first
    /// 2 MiB, not above the heap's top.
    fn shrink(&mut self, index: usize, end: usize) -> Result<(), Status> {
        let p = self.procs[index].as_mut().ok_or(Status::BadRequest)?;
        if !end.is_multiple_of(LARGE) || end < abi::HEAP_BASE + LARGE || end > p.brk {
            return Err(Status::BadRequest);
        }
        let mut gone = Vec::new();
        p.heap.retain(|&(at, f)| {
            let keep = at < end;
            if !keep {
                gone.push(f);
            }
            keep
        });
        p.brk = end;
        res::with(|r| gone.iter().try_for_each(|&f| r.free(f))).expect("free heap frames");
        Ok(())
    }
}

/// Heap pieces mapped with 4 KiB pages for want of a free 2 MiB block (`grow`, `MEMINFO`).
static SMALL_FALLBACKS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Whether `image` is the `/bin/login` built with this system: same length, same SHA-256
/// (both given to `init` at build time by xtask).
fn is_login(image: &[u8]) -> bool {
    matches_digest(image, env!("LOGIN_LEN"), env!("LOGIN_SHA256"))
}

/// Whether `image` is the `/sbin/net` built with this system.
fn is_net(image: &[u8]) -> bool {
    matches_digest(image, env!("NET_LEN"), env!("NET_SHA256"))
}

/// Whether `image` is the `/sbin/svcmgr` built with this system.
fn is_svcmgr(image: &[u8]) -> bool {
    matches_digest(image, env!("SVCMGR_LEN"), env!("SVCMGR_SHA256"))
}

fn matches_digest(image: &[u8], len: &str, sha256_hex: &str) -> bool {
    use sha2::{Digest, Sha256};
    if image.len() != len.parse().unwrap_or(0) {
        return false;
    }
    let want = sha256_hex.as_bytes();
    let got = Sha256::digest(image);
    want.len() == 64
        && got.iter().enumerate().all(|(i, b)| {
            let hex = |c: u8| (c as char).to_digit(16).unwrap_or(99) as u8;
            hex(want[2 * i]) << 4 | hex(want[2 * i + 1]) == *b
        })
}

/// Undoes `map_exec`: deleting the cap copies unmaps them from `init`.
/// Checks code `frames` (ADR-42, `CODE_SEAL`): an `.aot` file signed by one of `keys`, every
/// other byte zero. Returns the compiled module's length.
fn check_code(frames: &[(Slot, bool)], keys: &[[u8; 32]]) -> Result<u64, (Status, &'static str)> {
    let refused = |e: aotfile::Error| match e {
        aotfile::Error::Untrusted => (Status::NotPermitted, "signed by an untrusted key"),
        aotfile::Error::Signature => (Status::NotPermitted, "bad signature"),
        aotfile::Error::Format => (Status::BadRequest, "not an .aot file"),
        aotfile::Error::Length => (Status::BadRequest, "length does not match"),
        aotfile::Error::Trailing => (Status::BadRequest, "unsigned bytes after the module"),
    };
    let mut v: Option<aotfile::Verifier> = None;
    for (i, &(f, large)) in frames.iter().enumerate() {
        read_frame(f, large, |bytes| {
            let rest = if i == 0 {
                v = Some(aotfile::Verifier::new(aotfile::header(bytes, keys)?));
                &bytes[aotfile::HEADER..]
            } else {
                bytes
            };
            v.as_mut().unwrap().update(rest)
        })
        .map_err(|_| (Status::NoMemory, "cannot read it"))?
        .map_err(refused)?;
    }
    v.unwrap().finish().map(|h| h.len).map_err(refused)
}

/// Runs `f` on frame `f` (a large page if `large`) through a read-only mapping in `init`'s
/// `EXEC` view, which is free between requests.
fn read_frame<T>(frame: Slot, large: bool, f: impl FnOnce(&[u8]) -> T) -> Result<T, ResError> {
    let (size, at) = if large {
        (LARGE, INIT_EXEC_LARGE)
    } else {
        (PAGE, INIT_EXEC)
    };
    let copy = res::with(|r| -> Result<Slot, ResError> {
        let copy = r.alloc_copy(ROOT)?;
        abs(copy)
            .copy(&abs(frame), CapRights::all())
            .map_err(crate::kernel::err)
            .and_then(|()| vspace::map(r, ROOT, VSPACE.cap(), copy, at, Rights::R))
            .inspect_err(|_| {
                let _ = r.free(copy);
            })?;
        Ok(copy)
    })?;
    // SAFETY: mapped read-only at `at` until the copy is freed below.
    let out = f(unsafe { core::slice::from_raw_parts(at as *const u8, size) });
    unmap_exec(alloc::vec![copy]);
    Ok(out)
}

fn unmap_exec(copies: Vec<Slot>) {
    res::with(|r| copies.iter().try_for_each(|&c| r.free(c))).expect("unmap EXEC view");
}

/// `init`'s mapping of process `index`'s session page.
pub(crate) fn session(index: usize) -> *mut u8 {
    (INIT_SESSIONS + index * PAGE) as *mut u8
}

/// A process being built (not started yet).
pub(crate) struct Built {
    pub(crate) index: usize,
    pub(crate) tcb: Slot,
    pub(crate) vspace_slot: Slot,
    pub(crate) vspace: sel4::cap::VSpace,
    pub(crate) cnode: Slot,
    pub(crate) cnode_bits: usize,
    pub(crate) ep: Slot,
    pub(crate) ntfn: Option<Slot>,
    pub(crate) ready: Option<(Slot, Slot)>,
    pub(crate) replies: [Slot; abi::CAP_REPLY_COUNT],
    /// Its scheduling context (MCS, ADR-47).
    pub(crate) sc: Slot,
}

/// Slot `slot` of a process's CNode (`cnode` is its slot in init) of `2^bits` slots: programs
/// have `abi::CNODE_BITS`, servers `abi::SERVER_CNODE_BITS` (ADR-30).
pub(crate) fn slot_in(cnode: Slot, bits: usize, slot: usize) -> sel4::AbsoluteCPtr {
    cap::<sel4::cap_type::CNode>(cnode).absolute_cptr_from_bits_with_depth(slot as u64, bits)
}

const S: usize = abi::SERVER_CNODE_BITS;

/// A console badge: who runs (`uid`), on which terminal, and whether it is the desktop session.
fn console_badge(client: u64, handle: u64, (uid, tty, session): (u32, u8, bool)) -> u64 {
    let mark = if session { ipc::BADGE_SESSION } else { 0 };
    ipc::badge_with_tty(client, handle, uid as u64, tty as u64) | mark
}

/// Gives the process stdin/stdout/stderr handles to `ui` and the console session. The badges
/// carry who it runs as, so `ui` can keep some requests to root (`ui::MODE`).
pub(crate) fn console(
    r: &mut Allocator<Sel4>,
    p: &Built,
    ui: usize,
    ui_ep: Slot,
    ui_vspace: Slot,
    who: (u32, u8, bool),
) -> Result<Vec<Slot>, SpawnError> {
    let me = p.index as u64;
    for (slot, h) in [
        (abi::CAP_STDIN, 0),
        (abi::CAP_STDOUT, 1),
        (abi::CAP_STDERR, 2),
    ] {
        p.mint(slot, ui_ep, console_badge(me, h, who))?;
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
    .map_err(Into::into)
}

/// A send-only copy of notification `ntfn` at `dst`, badged `NOTIFY_BADGE | bits`.
pub(crate) fn send_only(dst: sel4::AbsoluteCPtr, ntfn: Slot, bits: u64) -> Result<(), SpawnError> {
    Ok(caps::send_only(dst, ntfn, abi::NOTIFY_BADGE | bits)?)
}

/// The same in a new slot of init's own.
pub(crate) fn send_cap(r: &mut Allocator<Sel4>, ntfn: Slot, bits: u64) -> Result<Slot, SpawnError> {
    let send = r.alloc_copy(ROOT)?;
    send_only(abs(send), ntfn, bits)?;
    Ok(send)
}

impl Built {
    pub(crate) fn slot(&self, slot: usize) -> sel4::AbsoluteCPtr {
        slot_in(self.cnode, self.cnode_bits, slot)
    }

    /// Puts a badged copy of endpoint/notification `src` into the process's CNode at `slot`;
    /// Write to send, GrantReply to call (also what a fault endpoint needs).
    pub(crate) fn mint(&self, slot: usize, src: Slot, badge: u64) -> Result<(), SpawnError> {
        let rights = CapRights::new(true, false, false, true);
        self.slot(slot)
            .mint(&abs(src), rights, badge)
            .map_err(kernel)
    }

    /// Puts a plain copy of `src` (any cap in init's CNode) at `slot`.
    pub(crate) fn copy(&self, slot: usize, src: Slot) -> Result<(), SpawnError> {
        self.slot(slot)
            .copy(&abs(src), CapRights::all())
            .map_err(kernel)
    }
}

/// Creates a notification bound to the process's thread (IRQs and wake-ups arrive while it waits
/// on its endpoint). Returns the notification's slot in `init`.
pub(crate) fn bind_notification(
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

/// Runs `fill` on a frame through a temporary mapping in `init`, then unmaps it. A frame that
/// will be executed is made visible to instruction fetches: aarch64 caches are not coherent
/// between data and instructions (Apple cores happen to keep them so; other cores do not).
/// Images and buffers at least this many pages come in one untyped piece (`frames_in_one_piece`).
const ONE_PIECE_PAGES: usize = 128;
/// The most objects one `untyped_retype` makes (`CONFIG_RETYPE_FAN_OUT_LIMIT`).
const RETYPE_FAN_OUT: usize = 256;

/// `pages` small frames of `owner` cut from one untyped piece (the next power of
/// two), each frame in a copy slot: one of init's CSlots a page instead of two or three (each
/// object in its own piece, with the halves split on the way). `/bin/wasm`'s 223-page image cost
/// about 800 CSlots a module; ten modules did not fit. The piece is the first slot returned;
/// freeing all of them, in any order, gives everything back (as `dma_alloc`'s pages).
pub(crate) fn frames_in_one_piece(
    r: &mut Allocator<Sel4>,
    owner: Owner,
    pages: usize,
    large: bool,
) -> Result<Vec<Slot>, ResError> {
    // large pages too (sysinit's framebuffer, `OBJ_PIECE`).
    let (size, kind) = if large {
        (LARGE, FrameObjectType::LargePage)
    } else {
        (PAGE, FrameObjectType::GRANULE)
    };
    let bits = (pages * size).next_power_of_two().trailing_zeros() as usize;
    let ut = r.alloc(owner, ObjectBlueprint::Untyped { size_bits: bits })?;
    let mut slots = Vec::with_capacity(pages + 1);
    slots.push(ut);
    let cnode = sel4::init_thread::slot::CNODE
        .cap()
        .absolute_cptr_for_self();
    let retype = |first: usize, n: usize| {
        cap::<sel4::cap_type::Untyped>(ut)
            .untyped_retype(&kind.blueprint(), &cnode, first, n)
            .map_err(|e| ResError::Kernel(e as u32))
    };
    // in a row, the kernel makes up to 256 frames a call (its fan-out limit).
    if let Some(first) = r.alloc_copies(owner, pages) {
        slots.extend((0..pages).map(|k| first + k as Slot));
        let made = (0..pages)
            .step_by(RETYPE_FAN_OUT)
            .try_for_each(|k| retype(first as usize + k, RETYPE_FAN_OUT.min(pages - k)));
        if let Err(e) = made {
            for &s in slots.iter().rev() {
                let _ = r.free(s);
            }
            return Err(e);
        }
        return Ok(slots);
    }
    for _ in 0..pages {
        let made = r.alloc_copy(owner).and_then(|frame| {
            slots.push(frame);
            retype(frame as usize, 1)
        });
        if let Err(e) = made {
            for &s in slots.iter().rev() {
                let _ = r.free(s);
            }
            return Err(e);
        }
    }
    Ok(slots)
}

pub(crate) fn fill_frame(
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
#[allow(clippy::too_many_arguments)]
fn build(
    owner: Owner,
    index: usize,
    image: &[u8],
    strings: &[&str],
    priority: u8,
    cnode_bits: usize,
    init_ep: Slot,
    cpu: Option<(u64, u64)>,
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

        // A large image (`/bin/wasm`): its frames from one piece.
        let one_piece = if pages.len() >= ONE_PIECE_PAGES {
            frames_in_one_piece(r, owner, pages.len(), false)?
        } else {
            Vec::new()
        };
        for (i, &(page, flags)) in pages.iter().enumerate() {
            let frame = match one_piece.get(i + 1) {
                Some(&f) => f,
                None => r.alloc(owner, FrameObjectType::GRANULE.blueprint())?,
            };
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
            map_new(r, owner, vspace, page, Rights::RW, false)?;
        }
        let ipc = map_new(r, owner, vspace, abi::IPC_BUFFER, Rights::RW, false)?;
        let arg_frame = r.alloc(owner, FrameObjectType::GRANULE.blueprint())?;
        fill_frame(r, arg_frame, false, |dst| dst.copy_from_slice(&argbuf))?;
        vspace::map(r, owner, vspace, arg_frame, abi::ARGS, Rights::R)?;

        let cnode = r.alloc(
            owner,
            ObjectBlueprint::CNode {
                size_bits: cnode_bits,
            },
        )?;
        let ep = r.alloc(owner, ObjectBlueprint::Endpoint)?;
        let tcb = r.alloc(owner, ObjectBlueprint::Tcb)?;
        let mut built = Built {
            index,
            sc: 0,
            tcb,
            vspace_slot,
            vspace,
            cnode,
            cnode_bits,
            ep,
            ntfn: None,
            ready: None,
            replies: [0; abi::CAP_REPLY_COUNT],
        };
        built.copy(abi::CAP_SERVE, ep)?;
        let thread = cap::<sel4::cap_type::Tcb>(tcb);
        thread
            .tcb_configure(
                cap(cnode),
                sel4::CNodeCapData::new(0, sel4::WORD_SIZE - cnode_bits),
                vspace,
                abi::IPC_BUFFER as sel4::Word,
                cap(ipc),
            )
            .map_err(kernel)?;
        // Its faults reach init badged with its index (MCS copies the cap into the TCB).
        let fault = r.alloc_copy(owner)?;
        abs(fault)
            .mint(
                &abs(init_ep),
                CapRights::new(true, false, false, true),
                abi::FAULT_BADGE | index as u64,
            )
            .map_err(kernel)?;
        // MCS (ADR-47): its `cpu` budget, else a 10 ms round-robin slice as before.
        let (budget, period) = cpu.unwrap_or((10_000, 10_000));
        built.sc = res::schedule_in(r, tcb, owner, priority, budget, period, Some(fault))?;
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
