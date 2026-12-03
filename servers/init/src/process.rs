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
/// The network card driver (ADR-35): one process per card.
static NIC: &[u8] = include_bytes!(env!("NIC_ELF"));
static BLK: &[u8] = include_bytes!(env!("BLK_ELF"));
/// The USB host: xHCI and HID (ADR-49).
static USB: &[u8] = include_bytes!(env!("USB_ELF"));
static DMAGUARD: &[u8] = include_bytes!(env!("DMAGUARD_ELF"));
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
/// PCI command register bits.
const BUS_MASTER: u16 = 1 << 2;
const INTX_DISABLE: u16 = 1 << 10;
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
/// The same for a buffer in large pages (`abi::EXEC_LARGE`).
const INIT_EXEC_LARGE: usize = INIT_EXEC + abi::EXEC_MAX;
/// `init`'s mapping of the page it shares with `devices` (its timer, `devices`' waiters).
const INIT_DEV_PAGE: usize = 0x62_0000_2000;
/// `init`'s mapping of the page it shares with `net`.
const INIT_NET_PAGE: usize = 0x62_0000_3000;
/// `init`'s mapping of the page `blk` and `fs` share: it sets the disk region's
/// address there.
const INIT_BLK_PAGE: usize = 0x62_0000_4000;
/// `init`'s mapping of the `HidPage`: it marks the ended clients of `usb` there.
const INIT_HID_PAGE: usize = 0x62_0000_5000;
/// ADR-51: the window table `dmaguard` reads, and the reports it writes.
const INIT_GUARD_TABLE: usize = 0x62_0000_6000;
const INIT_GUARD_REPORTS: usize = 0x62_0000_7000;

/// Passive servers given their own scheduling context back when a program ended under them
/// (ADR-50), for the self-test.
pub static RESCUES: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
/// `init`'s mapping of the system log ring it shares with `fs` (`abi::LOG_PAGES` pages).
const INIT_LOG: usize = 0x62_0010_0000;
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
/// `devices`' timer thread (ADR-47): above every service, so wake-ups are on time; its
/// scheduling context limits it to 200 µs a period.
const PRIO_TIMER: u8 = 250;
const PRIO_FS: u8 = 185;
/// The same as `fs`: drivers sharing a PCIe line must not starve each other. If one has to
/// wait (a new `net` starting while its card holds the shared line), round robin still gives it
/// the CPU (ADR-24).
const PRIO_NET: u8 = PRIO_FS;
/// A card's driver: the same as `net` (and `fs`, whose line it may share, ADR-24). `net`'s
/// doorbell then wakes it without preempting `net`, so it sends the frames of a whole pass at
/// once; one above `net`, it ran for each frame (two switches a frame: VirtualBox downloads
/// at 13-15 MB/s instead of 19-25).
const PRIO_NIC: u8 = PRIO_NET;
/// The disk's driver: the same as `fs`, for the reasons `nic` is `net`'s: `fs`'s
/// doorbell wakes it without preempting `fs`, and it may share the disk's line with `nic`.
const PRIO_BLK: u8 = PRIO_FS;
/// The USB host: the same, as it may share a line with them (ADR-24). Its doorbell
/// wakes `ui`, above it, at once.
const PRIO_USB: u8 = PRIO_FS;
/// `dmaguard`, passive (ADR-50), runs at the priority of its highest caller.
const PRIO_GUARD: u8 = PRIO_UI;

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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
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
}

struct Process {
    pid: Pid,
    kind: Kind,
    name: [u8; 16],
    tcb: Slot,
    /// Its scheduling context; a passive server's is bound to its notification (ADR-50).
    sc: Slot,
    passive: bool,
    vspace: Slot,
    /// The process's own endpoint (`CAP_SERVE`): where its clients send.
    ep: Slot,
    cnode: Slot,
    /// Its CNode has `2^cnode_bits` slots.
    cnode_bits: usize,
    /// Programs: their ready notification (`CAP_READY`, ADR-30), and `init`'s badged send cap
    /// to it (`poll::FROM_INIT`).
    ready: Option<(Slot, Slot)>,
    /// Servers: the notification bound to the thread.
    ntfn: Option<Slot>,
    /// Servers, and programs that serve (`REPLIES`): the reply objects at `CAP_REPLY_*` (init
    /// keeps these originals; 0: none): calls still bound to them when it dies end with
    /// `Closed` (ADR-47).
    replies: [Slot; abi::CAP_REPLY_COUNT],
    /// Servers: where the next `MAP_PCI` BAR goes.
    mmio_next: usize,
    /// Servers: the PCI functions it maps (`MAP_PCI`), whose INTx is disabled when it ends.
    pci: Vec<usize>,
    /// ADR-51: its `dmaguard` window, if it drives a device through it.
    window: Option<usize>,
    /// The pid of the `dmaguard` that opened it: only that one is asked to `DROP` it (a new
    /// one, still starting, would be calling `init` while `init` waits on it).
    window_guard: Pid,
    /// The frames of its `fs` and console sessions, to share again with a restarted server.
    fs_frames: Vec<Slot>,
    ui_frames: Vec<Slot>,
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

/// A card a `nic` drives: a PCI function, or a virtio-mmio transport: its
/// registers' address, their page and its IRQ handler, both init's, made at boot.
#[derive(Clone, Copy)]
enum NicCard {
    Pci(u16),
    Mmio { pa: u64, page: Slot, irq: Slot },
}

/// The hardware the system servers drive, read from the DTB once.
#[derive(Clone)]
struct Hw {
    /// The PL011's interrupt; `None`: no serial port.
    uart_spi: Option<usize>,
    uart_quirk: bool,
    rtc: u64,
    rtc_spi: Option<usize>,
    /// The PL061's address and interrupt, when it has a power button.
    gpio: Option<(u64, usize)>,
    power: Option<u32>,
    pcie: Option<crate::dtb::Pcie>,
    /// The `fw_cfg` device's registers, for `ui`'s `ramfb`.
    fw_cfg: Option<u64>,
}

fn ui_page() -> &'static abi::UiPage {
    // SAFETY: mapped at INIT_UI_PAGE in start_servers before any use; fields are atomics.
    unsafe { &*(INIT_UI_PAGE as *const abi::UiPage) }
}

fn blk_page() -> &'static abi::BlkPage {
    // SAFETY: mapped at INIT_BLK_PAGE in disk_shared before any use; fields are atomics.
    unsafe { &*(INIT_BLK_PAGE as *const abi::BlkPage) }
}

fn hid_page() -> &'static abi::HidPage {
    // SAFETY: mapped at INIT_HID_PAGE in Processes::hid_page before any use; all atomics.
    unsafe { &*(INIT_HID_PAGE as *const abi::HidPage) }
}

fn net_page() -> &'static abi::NetPage {
    // SAFETY: mapped at INIT_NET_PAGE in start_net before any use; fields are atomics.
    unsafe { &*(INIT_NET_PAGE as *const abi::NetPage) }
}

fn dev_page() -> &'static abi::DevPage {
    // SAFETY: mapped at INIT_DEV_PAGE in start_servers before any use; fields are atomics.
    unsafe { &*(INIT_DEV_PAGE as *const abi::DevPage) }
}

/// The drivers of one PCIe INTx line. With one, the line signals it directly and it
/// acknowledges the line itself. With more (`shared`), the line signals `init`, which signals
/// every driver; each driver's `CAP_IRQ` is then a send cap to `init`'s notification (badge
/// `NOTIFY_PCI_ACK0 << (8 * line + k)`), so its "acknowledge" tells `init` it is done, and
/// `init` acknowledges the line once all are. A driver that acknowledged the line itself while
/// another device still asserted it would make it fire again at once, waking that driver (if of
/// higher priority) before the other could run: a livelock seen on QEMU and VirtualBox.
#[derive(Default)]
struct PciLine {
    /// Process index and `init`'s send cap to its notification (`NOTIFY_IRQ`), per slot `k`.
    holders: [Option<(usize, Slot)>; 8],
    shared: bool,
    /// Drivers signalled and not done yet (bit `k`).
    pending: u8,
    /// `init`'s badged send cap the line signals once shared.
    to_init: Option<Slot>,
    /// Interrupts since `window` began (counter ticks), to catch a storm.
    window: u64,
    count: u32,
    /// A storming line is acknowledged only at this time (counter ticks).
    held_until: Option<u64>,
}

/// More interrupts than this in 10 ms on a shared line is a storm: a device asserting it that
/// no driver clears (VirtualBox may keep the line up after a driver dies; the earlier open
/// issue). Its acknowledgement then waits 1 ms, so the storm cannot keep `init` (the highest
/// priority) from answering anyone else, such as the new driver that will clear the device.
const STORM: u32 = 500;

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
    ep: Slot,
    /// The reply object the next request's caller is bound to (MCS); a deferred `WAIT` keeps it.
    reply: Slot,
    noisy: LogLimit,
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
    /// The drivers of each PCIe INTx line (ADR-24).
    pci_lines: [PciLine; 4],
    pci_irq_base: usize,
    /// The page shared with `fs`, and the send cap to its notification (`NOTIFY_CLIENTS`).
    fs_page: Option<Slot>,
    fs_signal: Option<Slot>,
    /// Send cap to `fs`'s notification with `NOTIFY_POWER` (the power button).
    fs_power: Option<Slot>,
    /// Signal cap to `fs`: the system log has new records.
    fs_log: Option<Slot>,
    /// The system log ring's frames.
    log_frames: Vec<Slot>,
    /// `net`: its process, the page it shares with `init`, the send cap to its
    /// notification (`NOTIFY_CLIENTS`).
    net: Option<usize>,
    /// each card's `nic` process, PCI function and shared region (frames owned by
    /// init, so the region outlives both `nic` and `net` starting again).
    nics: [Option<usize>; abi::nic::MAX],
    nic_cards: Vec<NicCard>,
    nic_regions: Vec<Vec<Slot>>,
    /// The virtio-mmio cards found at boot; they come after the PCI ones in `nic_cards`.
    mmio_nics: Vec<NicCard>,
    net_page: Option<Slot>,
    net_signal: Option<Slot>,
    /// ADR-48: `blk`, and what it shares with `fs`: the page of requests and the
    /// disk region (DMA; one large page, or small pages in order), made once, owned by `init`.
    blk: Option<usize>,
    blk_page: Option<Slot>,
    /// ADR-49: `usb`, and the page of input events it shares with `ui`, made once,
    /// owned by `init`.
    usb: Option<usize>,
    hid_page: Option<Slot>,
    /// Send cap to `usb`'s notification with `NOTIFY_CLIENTS`.
    usb_signal: Option<Slot>,
    /// ADR-51: `dmaguard`, init's own cap to it (badge handle 1: `DROP`), and the
    /// table and reports pages (init's, kept for good).
    guard: Option<usize>,
    guard_call: Option<Slot>,
    guard_pages: Option<(Slot, Slot)>,
    /// the page of the "bad driver" test and its checksum.
    #[cfg(feature = "selftest")]
    dma_victim: Option<(Slot, u64)>,
    disk_region: Vec<Slot>,
    /// The hardware the servers drive, from the DTB, for restarts.
    hw: Option<Hw>,
    /// Objects that outlive a server, so it can start again: `ui`'s page, the IRQ handlers
    /// (created while `init` still held IRQControl), `devices`' page, `init`'s notification.
    ui_page: Option<Slot>,
    ui_irq: Option<Slot>,
    gpio_irq: Option<Slot>,
    /// The PL031's alarm interrupt: `devices`' backup for its timer.
    rtc_irq: Option<Slot>,
    dev_page: Option<Slot>,
    /// Send cap to `devices`' notification (`NOTIFY_INIT_TIMER`).
    dev_signal: Option<Slot>,
    init_ntfn: Option<Slot>,
    /// The service manager's table.
    pub services: Vec<crate::services::Service>,
    /// ADR-42: the keys trusted to sign compiled modules (`/etc/aot-keys`, from fs).
    aot_keys: Vec<[u8; 32]>,
    /// Set while `svc restart` ends a service: no crash is counted.
    manual: bool,
    devices_started: bool,
    /// The leader's image (`/bin/login`), from `fs` (`LEADER_IMAGE`); kept to start it again.
    leader_image: Option<Vec<u8>>,
    /// ADR-46: the service manager: its image (`SVCMGR_IMAGE`, kept to start it
    /// again), its process while it runs, when to start it again after it ended, and the
    /// processes it left (its children), which the next one takes over.
    svcmgr_image: Option<Vec<u8>>,
    svcmgr: Option<usize>,
    svcmgr_due: Option<u64>,
    svcmgr_orphans: Vec<usize>,
    /// Send cap to `ui`'s notification (`NOTIFY_LOG`).
    ui_signal: Option<Slot>,
    /// `devices` said it is up (`DEVICES_READY`): `ui` may call it.
    devices_ready: bool,
    /// Per terminal: the process that gets its input.
    foreground: [Option<usize>; abi::TTYS],
    /// The process whose window has the focus (`FOCUS`), running a step above the others.
    focused: Option<usize>,
    /// Ended processes nobody waited for yet: pid, exit code, parent's pid (0: none).
    exited: Vec<(Pid, i64, Pid)>,
    waiters: Vec<Waiter>,
    /// RAM at boot, for `MEMINFO`.
    total_ram: u64,
    /// Arguments for the shell when (re)started.
    leader_args: &'static [&'static str],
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
        let reply = res::with(|r| r.alloc(ROOT, ObjectBlueprint::Reply)).expect("init reply");
        Processes {
            ep,
            reply,
            procs: (0..MAX_PROCESSES).map(|_| None).collect(),
            next_pid: 1,
            noisy: LogLimit::default(),
            ui: None,
            devices: None,
            fs: None,
            ecam: Vec::new(),
            pci_irqs: [None; 4],
            pci_lines: Default::default(),
            pci_irq_base: 0,
            fs_page: None,
            fs_signal: None,
            fs_power: None,
            fs_log: None,
            log_frames: Vec::new(),
            net: None,
            nics: [None; abi::nic::MAX],
            nic_cards: Vec::new(),
            nic_regions: Vec::new(),
            mmio_nics: Vec::new(),
            net_page: None,
            net_signal: None,
            blk: None,
            blk_page: None,
            usb: None,
            hid_page: None,
            usb_signal: None,
            guard: None,
            guard_call: None,
            guard_pages: None,
            #[cfg(feature = "selftest")]
            dma_victim: None,
            disk_region: Vec::new(),
            hw: None,
            ui_page: None,
            ui_irq: None,
            gpio_irq: None,
            rtc_irq: None,
            dev_page: None,
            dev_signal: None,
            init_ntfn: None,
            services: crate::services::table(),
            aot_keys: Vec::new(),
            manual: false,
            devices_started: false,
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

    /// Starts the system services: `ui` (console: the PL011, its interrupt, `init`'s log
    /// output), `devices` (time, power, PCI, randomness) and `fs` (the disk). The hardware comes
    /// from the DTB; the IRQ handlers are created now, while `init` holds IRQControl, and stay
    /// `init`'s, so each service can start again.
    pub fn start_servers(&mut self, dtb: &fdt::Fdt) -> Result<(), SpawnError> {
        let pl011 = crate::dtb::device(dtb, "arm,pl011");
        let rtc = crate::dtb::device(dtb, "arm,pl031").ok_or(SpawnError::NoSuchProgram)?;
        let gpio = crate::dtb::device(dtb, "arm,pl061");
        let hw = Hw {
            uart_spi: pl011.and_then(|d| d.irq),
            uart_quirk: crate::dtb::has_property(dtb, "arm,pl011", "os,imsc-inverted"),
            rtc: rtc.paddr,
            rtc_spi: rtc.irq,
            power: crate::dtb::power_button_pin(dtb).filter(|_| gpio.is_some()),
            gpio: gpio.and_then(|g| Some((g.paddr, g.irq?))),
            pcie: crate::dtb::pcie(dtb),
            fw_cfg: crate::dtb::device(dtb, "qemu,fw-cfg-mmio").map(|d| d.paddr),
        };
        let handler = |spi: usize| {
            res::with(|r| -> Result<Slot, SpawnError> {
                let irq = r.alloc_copy(ROOT)?;
                IRQ_CONTROL
                    .cap()
                    .irq_control_get_trigger(spi as _, false, &abs(irq))
                    .map_err(kernel)?;
                Ok(irq)
            })
        };
        self.ui_irq = hw.uart_spi.map(handler).transpose()?;
        if let (Some((_, spi)), Some(_)) = (hw.gpio, hw.power) {
            self.gpio_irq = Some(handler(spi)?);
        }
        // Not fatal: `devices` then has no backup for its timer.
        self.rtc_irq = hw.rtc_spi.and_then(|spi| handler(spi).ok());
        if let Some(pcie) = &hw.pcie {
            for i in 0..4 {
                self.pci_irqs[i] = Some(handler(pcie.irq + i)?);
            }
            self.pci_irq_base = pcie.irq;
        }
        self.mmio_nics = find_mmio_nics(dtb, handler)?;
        // init's own notification, bound to its thread: its timer (restart backoff) arrives on
        // its endpoint, signalled by devices at DevPage::init_deadline.
        let (ntfn, page) = res::with(|r| -> Result<(Slot, Slot), SpawnError> {
            let ntfn = r.alloc(ROOT, ObjectBlueprint::Notification)?;
            TCB.cap().tcb_bind_notification(cap(ntfn)).map_err(kernel)?;
            let page = r.alloc(ROOT, FrameObjectType::GRANULE.blueprint())?;
            vspace::map(r, ROOT, VSPACE.cap(), page, INIT_DEV_PAGE, Rights::RW)?;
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
            Ok((ntfn, page))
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
        self.hw = Some(hw);
        // Before every driver: they call it from their start (ui too, for its screen).
        self.start_dmaguard()?;
        self.start_ui()?;
        self.start_devices()?;
        if let Err(e) = self.start_blk() {
            log::error!("blk: cannot start: {e:?}");
        }
        // Headless too: a keyboard on the VM's xHCI types into the console.
        if let Err(e) = self.start_usb() {
            log::error!("usb: cannot start: {e:?}");
        }
        self.start_fs()
    }

    /// Starts `ui` (again after a crash: the page, the UART and the IRQ handler are reused,
    /// and every process gets its console back).
    fn start_ui(&mut self) -> Result<(), SpawnError> {
        let restart = self.ui_page.is_some();
        let page = match self.ui_page {
            Some(page) => page,
            None => {
                let page = res::with(|r| -> Result<Slot, SpawnError> {
                    let page = r.alloc(ROOT, FrameObjectType::GRANULE.blueprint())?;
                    vspace::map(r, ROOT, VSPACE.cap(), page, INIT_UI_PAGE, Rights::RW)?;
                    Ok(page)
                })?;
                ui_page()
                    .foreground
                    .iter()
                    .for_each(|f| f.store(u32::MAX, Ordering::Release));
                self.ui_page = Some(page);
                page
            }
        };
        let quirk = self.hw.as_ref().is_some_and(|h| h.uart_quirk);
        // Headless: no screen, so ui is not given the device ramfb is set up through.
        let fw_cfg = (!cfg!(feature = "headless"))
            .then(|| self.hw.as_ref().and_then(|h| h.fw_cfg))
            .flatten();
        let mut strings = alloc::vec!["ui"];
        if quirk {
            strings.push("imsc-inverted");
        }
        if fw_cfg.is_some() {
            strings.push("fw-cfg");
        }
        // Latency and redraw METRIC lines: test builds only (not on a user's console).
        if cfg!(feature = "selftest") {
            strings.push("metrics");
        }
        let irq = self.ui_irq;
        let uart = crate::console::uart_frame();
        if uart == 0 {
            strings.push("no-uart");
        }
        if let Some(old) = self.ui_signal.take() {
            let _ = res::delete(old); // its notification died with the old ui
        }
        let hid = self.hid_page()?;
        let memory = self.memory_of(Kind::Ui);
        let mut signal = None;
        // ADR-51: its screen through dmaguard (ramfb's record holds an address).
        let side = fw_cfg.and(self.free_window());
        let ui = self.create(
            Kind::Ui,
            UI,
            "ui",
            &strings,
            PRIO_UI,
            None,
            (0, 0, 0),
            memory,
            |r, p| {
                let owner = owner_of(p.index);
                let copy = r.alloc_copy(owner)?;
                abs(copy)
                    .copy(&abs(page), CapRights::all())
                    .map_err(kernel)?;
                vspace::map(r, owner, p.vspace, copy, abi::UI_PAGE, Rights::RW)?;
                let ntfn = bind_notification(r, owner, p)?;
                p.copy(abi::CAP_NOTIFICATION, ntfn)?;
                let send = r.alloc_copy(ROOT)?;
                abs(send)
                    .mint(
                        &abs(ntfn),
                        CapRights::write_only(),
                        abi::NOTIFY_BADGE | abi::NOTIFY_LOG,
                    )
                    .map_err(kernel)?;
                signal = Some(send);
                map_copies(r, owner, p.vspace, &[hid], abi::usb::PAGE_AT)?;
                // The frame init printed through so far; init keeps it for panics only.
                if uart != 0 {
                    let frame = r.alloc_copy(owner)?;
                    abs(frame)
                        .copy(&abs(uart), CapRights::all())
                        .map_err(kernel)?;
                    vspace::map(r, owner, p.vspace, frame, abi::UART, Rights::Device)?;
                }
                if let (Some(pa), Some(g)) = (fw_cfg, side) {
                    // The registers are dmaguard's alone; ui asks it (RAMFB_SHOW).
                    use abi::dmaguard as d;
                    open_window(r, p, g, d::RAMFB)?;
                    let regs = r.alloc_device(owner, FrameObjectType::GRANULE.blueprint(), pa)?;
                    guard_map(
                        r,
                        owner,
                        g,
                        regs,
                        d::W_BAR + d::BAR_MMIO * d::BAR_SPAN,
                        Rights::Device,
                    )?;
                    let w = &guard_table().windows[g.window];
                    w.bar_pa[d::BAR_MMIO].store(pa, Ordering::Relaxed);
                    w.bar_len[d::BAR_MMIO].store(PAGE as u64, Ordering::Release);
                }
                match irq {
                    Some(irq) => bind_irq(r, owner, p, irq, ntfn),
                    None => Ok(()),
                }
            },
        )?;
        self.ui = Some(ui);
        self.set_window(ui, side);
        self.ui_signal = signal;
        if let Some(signal) = signal {
            crate::console::hand_over(INIT_UI_PAGE, signal);
        }
        self.service_started(crate::services::Which::Ui, ui);
        if restart {
            self.reconnect_ui()?;
            self.ready_restarted(ui);
            self.connect_usb()?;
        }
        self.give_ui_devices()
    }

    /// Once `devices` is up (`DEVICES_READY`), `ui` gets a handle to it (sleeps, its timers'
    /// alarm) and `devices` a send cap for that alarm.
    /// Earlier, `ui` calling `devices` while `devices` prints through `ui` would deadlock.
    fn give_ui_devices(&mut self) -> Result<(), SpawnError> {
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
        alarm
            .mint(
                &abs(ui_ntfn),
                CapRights::write_only(),
                abi::NOTIFY_BADGE | abi::NOTIFY_TIMER,
            )
            .map_err(kernel)?;
        Ok(())
    }

    /// Starts `devices`. IRQControl and the SMC cap move to it (they cannot be copied) and
    /// come back to `init` if it ends.
    fn start_devices(&mut self) -> Result<(), SpawnError> {
        let restart = self.devices_started;
        let hw = self.hw.clone().ok_or(SpawnError::NoSuchProgram)?;
        let power_arg = hw.power.map(|pin| alloc::format!("power={pin}"));
        let rtc_arg = self.rtc_irq.map(|_| String::from("rtc-alarm"));
        let pci_args = hw.pcie.as_ref().map(|p| {
            [
                alloc::format!("pci-mmio={:#x}:{:#x}", p.mmio, p.mmio_len),
                alloc::format!("pci-irq={}", p.irq),
            ]
        });
        let strings: Vec<&str> = core::iter::once("devices")
            .chain(power_arg.iter().map(String::as_str))
            .chain(rtc_arg.iter().map(String::as_str))
            .chain(pci_args.iter().flatten().map(String::as_str))
            .collect();
        let ui = self.ui.ok_or(SpawnError::NoSuchProgram)?;
        let (ui_ep, ui_vspace) = self.procs[ui].as_ref().map(|p| (p.ep, p.vspace)).unwrap();
        let fs_ntfn = self
            .fs
            .and_then(|f| self.procs[f].as_ref())
            .and_then(|p| p.ntfn);
        let net_ntfn = self
            .net
            .and_then(|n| self.procs[n].as_ref())
            .and_then(|p| p.ntfn);
        let (gpio_irq, init_ntfn, page) = (self.gpio_irq, self.init_ntfn, self.dev_page);
        let rtc_irq = self.rtc_irq;
        if let Some(old) = self.dev_signal.take() {
            let _ = res::delete(old);
        }
        let memory = self.memory_of(Kind::Devices);
        let (mut ecam, mut frames, mut signal) = (Vec::new(), Vec::new(), None);
        let init_ep = self.ep;
        let side = self.free_window();
        let devices = self.create(
            Kind::Devices,
            DEVICES,
            "devices",
            &strings,
            PRIO_DEVICES,
            None,
            (0, 0, 0),
            memory,
            |r, p| {
                let owner = owner_of(p.index);
                // A console, for its messages (the entropy measurement at start).
                frames = console(r, p, ui, ui_ep, ui_vspace, (0, 0, false))?;
                // ADR-51: its virtio-rng goes through dmaguard.
                if let Some(g) = side {
                    open_window(r, p, g, abi::dmaguard::VIRTIO_PCI)?;
                }
                let device = FrameObjectType::GRANULE.blueprint();
                let frame = r.alloc_device(owner, device, hw.rtc)?;
                vspace::map(r, owner, p.vspace, frame, abi::RTC, Rights::Device)?;
                let ntfn = bind_notification(r, owner, p)?;
                p.mint(
                    abi::CAP_NOTIFICATION,
                    ntfn,
                    abi::NOTIFY_BADGE | abi::NOTIFY_TIMER,
                )?;
                if let (Some((paddr, _)), Some(irq)) = (hw.gpio, gpio_irq) {
                    let frame = r.alloc_device(owner, device, paddr)?;
                    vspace::map(r, owner, p.vspace, frame, abi::GPIO, Rights::Device)?;
                    bind_irq(r, owner, p, irq, ntfn)?;
                }
                if let Some(irq) = rtc_irq {
                    bind_irq_as(r, owner, p, irq, ntfn, abi::CAP_RTC_IRQ, abi::NOTIFY_RTC)?;
                }
                if let Some(pcie) = &hw.pcie {
                    // Bus 0 of the ECAM: the only bus with devices on both targets.
                    for off in (0..abi::ECAM_SIZE).step_by(abi::PAGE) {
                        let frame = r.alloc_device(owner, device, pcie.ecam + off as u64)?;
                        vspace::map(r, owner, p.vspace, frame, abi::ECAM + off, Rights::Device)?;
                        ecam.push(frame);
                    }
                }
                if let (Some(page), Some(init_ntfn)) = (page, init_ntfn) {
                    let copy = r.alloc_copy(owner)?;
                    abs(copy)
                        .copy(&abs(page), CapRights::all())
                        .map_err(kernel)?;
                    vspace::map(r, owner, p.vspace, copy, abi::DEV_PAGE, Rights::RW)?;
                    p.slot(abi::CAP_INIT_ALARM)
                        .mint(
                            &abs(init_ntfn),
                            CapRights::write_only(),
                            abi::NOTIFY_BADGE | abi::NOTIFY_TIMER,
                        )
                        .map_err(kernel)?;
                }
                let send = r.alloc_copy(ROOT)?;
                abs(send)
                    .mint(
                        &abs(ntfn),
                        CapRights::write_only(),
                        abi::NOTIFY_BADGE | abi::NOTIFY_INIT_TIMER,
                    )
                    .map_err(kernel)?;
                signal = Some(send);
                if let Some(net_ntfn) = net_ntfn {
                    p.slot(abi::CAP_NET_ALARM)
                        .mint(
                            &abs(net_ntfn),
                            CapRights::write_only(),
                            abi::NOTIFY_BADGE | abi::NOTIFY_TIMER,
                        )
                        .map_err(kernel)?;
                }
                if let Some(fs_ntfn) = fs_ntfn {
                    p.slot(abi::CAP_ALARM)
                        .mint(
                            &abs(fs_ntfn),
                            CapRights::write_only(),
                            abi::NOTIFY_BADGE | abi::NOTIFY_TIMER,
                        )
                        .map_err(kernel)?;
                }
                // ADR-47: its timer thread, in its address space and CSpace, started
                // by devices (its code is there). Its context's period is set at each wake-up
                // (`usertimer`); high priority, a 200 µs budget each period.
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
                // The SMC cap: devices becomes its only holder (it powers off).
                p.slot(abi::CAP_SMC)
                    .move_(&abs(SMC.cptr().bits() as Slot))
                    .map_err(kernel)?;
                Ok(())
            },
        )?;
        self.procs[devices].as_mut().unwrap().ui_frames = frames;
        self.set_window(devices, side);
        self.devices = Some(devices);
        self.devices_started = true;
        self.ecam = ecam;
        self.dev_signal = signal;
        self.service_started(crate::services::Which::Devices, devices);
        if restart {
            self.reconnect_devices()?;
            self.ready_restarted(devices);
            self.connect_usb()?;
        }
        Ok(())
    }

    /// Before `devices` is freed: the SMC cap comes back to `init`.
    fn take_back_controls(&mut self, p: &Process) {
        let cnode = p.cnode;
        let back = |slot: usize, to: Slot| abs(to).move_(&slot_in(cnode, S, slot));
        if back(abi::CAP_SMC, SMC.cptr().bits() as Slot).is_err() {
            log::error!("devices: cannot take back the SMC cap; it will not start again");
        }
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
        let mut fs_args: Vec<&str> = Vec::new();
        if cfg!(feature = "selftest") {
            fs_args.push("--selftest");
        }
        if let Some(old) = self.fs_power.take() {
            let _ = res::delete(old);
        }
        if let Some(old) = self.fs_log.take() {
            crate::console::set_log_signal(0);
            let _ = res::delete(old);
        }
        let log_frames = self.log_frames.clone();
        let (blk_page, region) = self.disk_shared()?;
        let (mut signal, mut power, mut log, mut frames) = (None, None, None, Vec::new());
        let fs_strings: Vec<&str> = core::iter::once("fs")
            .chain(fs_args.iter().copied())
            .collect();
        let memory = self.memory_of(Kind::Fs);
        let fs = self.create(
            Kind::Fs,
            FS,
            "fs",
            &fs_strings,
            PRIO_FS,
            None,
            (0, 0, 0),
            memory,
            |r, p| {
                let owner = owner_of(p.index);
                frames = console(r, p, ui, ui_ep, ui_vspace, (0, 0, false))?;
                p.mint(abi::CAP_DEVICES, devices_ep, ipc::badge(p.index as u64, 0))?;
                let ntfn = bind_notification(r, owner, p)?;
                p.copy(abi::CAP_NOTIFICATION, ntfn)?;
                let copy = r.alloc_copy(owner)?;
                abs(copy)
                    .copy(&abs(page), CapRights::all())
                    .map_err(kernel)?;
                vspace::map(r, owner, p.vspace, copy, abi::FS_PAGE, Rights::RW)?;
                map_copies(r, owner, p.vspace, &[blk_page], abi::blk::PAGE_AT)?;
                map_copies(r, owner, p.vspace, &region, abi::DMA)?;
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
                let send = r.alloc_copy(ROOT)?;
                abs(send)
                    .mint(
                        &abs(ntfn),
                        CapRights::write_only(),
                        abi::NOTIFY_BADGE | abi::NOTIFY_LOG,
                    )
                    .map_err(kernel)?;
                log = Some(send);
                for (k, &frame) in log_frames.iter().enumerate() {
                    let copy = r.alloc_copy(owner)?;
                    abs(copy)
                        .copy(&abs(frame), CapRights::all())
                        .map_err(kernel)?;
                    vspace::map(r, owner, p.vspace, copy, abi::LOG + k * PAGE, Rights::RW)?;
                }
                let alarm = slot_in(devices_cnode, S, abi::CAP_ALARM);
                let _ = alarm.delete();
                alarm
                    .mint(
                        &abs(ntfn),
                        CapRights::write_only(),
                        abi::NOTIFY_BADGE | abi::NOTIFY_TIMER,
                    )
                    .map_err(kernel)
            },
        )?;
        self.procs[fs].as_mut().unwrap().ui_frames = frames;
        self.fs = Some(fs);
        self.connect_blk()?;
        self.fs_signal = signal;
        self.fs_power = power;
        self.fs_log = log;
        if let Some(log) = log {
            crate::console::set_log_signal(log);
        }
        self.service_started(crate::services::Which::Fs, fs);
        Ok(())
    }

    /// Starts `net` from `/sbin/net`'s image: the network card's driver and TCP/IP
    /// (ADR-3, ADR-24). It prints through `ui`, uses `devices` for time and its alarm, and takes
    /// its card itself (`MAP_PCI`, `PCI_IRQ`, `DMA_ALLOC`). Running programs get a handle.
    fn start_net(&mut self, image: &[u8]) -> Result<(), SpawnError> {
        let (ui, devices) = (
            self.ui.ok_or(SpawnError::NoSuchProgram)?,
            self.devices.ok_or(SpawnError::NoSuchProgram)?,
        );
        let (ui_ep, ui_vspace) = self.procs[ui].as_ref().map(|p| (p.ep, p.vspace)).unwrap();
        let (devices_ep, devices_cnode) = self.procs[devices]
            .as_ref()
            .map(|p| (p.ep, p.cnode))
            .unwrap();
        let page = match self.net_page {
            Some(page) => page,
            None => {
                let page = res::with(|r| -> Result<Slot, SpawnError> {
                    let page = r.alloc(ROOT, FrameObjectType::GRANULE.blueprint())?;
                    vspace::map(r, ROOT, VSPACE.cap(), page, INIT_NET_PAGE, Rights::RW)?;
                    Ok(page)
                })?;
                self.net_page = Some(page);
                page
            }
        };
        if let Some(old) = self.net_signal.take() {
            let _ = res::delete(old); // its notification died with the old net
        }
        let (mut signal, mut frames, mut fs_frames) = (None, Vec::new(), Vec::new());
        let fs = self
            .fs
            .and_then(|f| self.procs[f].as_ref().map(|p| (f, p.ep, p.vspace)));
        // The cards devices found (DevPage), each with its shared region (made once).
        self.nic_cards = dev_page()
            .nics
            .iter()
            .filter_map(|n| n.load(Ordering::Acquire).checked_sub(1))
            .map(|bdf| NicCard::Pci(bdf as u16))
            .chain(self.mmio_nics.iter().copied())
            .take(abi::nic::MAX)
            .collect();
        while self.nic_regions.len() < self.nic_cards.len() {
            let frames = res::with(|r| -> Result<Vec<Slot>, SpawnError> {
                (0..abi::nic::SIZE / PAGE)
                    .map(|_| Ok(r.alloc(ROOT, FrameObjectType::GRANULE.blueprint())?))
                    .collect()
            })?;
            self.nic_regions.push(frames);
        }
        net_page()
            .ports
            .store(self.nic_cards.len() as u32, Ordering::Release);
        let regions = self.nic_regions.clone();
        let memory = self.memory_of(Kind::Net);
        let net = self.create(
            Kind::Net,
            image,
            "net",
            &net_args(),
            PRIO_NET,
            None,
            (0, 0, 0),
            memory,
            |r, p| {
                let owner = owner_of(p.index);
                frames = console(r, p, ui, ui_ep, ui_vspace, (0, 0, false))?;
                p.mint(abi::CAP_DEVICES, devices_ep, ipc::badge(p.index as u64, 0))?;
                // Files (`/etc/network`), as root.
                if let Some((fs, fs_ep, fs_vspace)) = fs {
                    p.mint(abi::CAP_FS, fs_ep, ipc::badge(p.index as u64, 0))?;
                    fs_frames = share(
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
                let ntfn = bind_notification(r, owner, p)?;
                p.copy(abi::CAP_NOTIFICATION, ntfn)?;
                let copy = r.alloc_copy(owner)?;
                abs(copy)
                    .copy(&abs(page), CapRights::all())
                    .map_err(kernel)?;
                vspace::map(r, owner, p.vspace, copy, abi::NET_PAGE, Rights::RW)?;
                for (i, frames) in regions.iter().enumerate() {
                    let at = abi::nic::PORTS + i * abi::nic::STRIDE;
                    map_copies(r, owner, p.vspace, frames, at)?;
                }
                let send = r.alloc_copy(ROOT)?;
                abs(send)
                    .mint(
                        &abs(ntfn),
                        CapRights::write_only(),
                        abi::NOTIFY_BADGE | abi::NOTIFY_CLIENTS,
                    )
                    .map_err(kernel)?;
                signal = Some(send);
                let alarm = slot_in(devices_cnode, S, abi::CAP_NET_ALARM);
                let _ = alarm.delete();
                alarm
                    .mint(
                        &abs(ntfn),
                        CapRights::write_only(),
                        abi::NOTIFY_BADGE | abi::NOTIFY_TIMER,
                    )
                    .map_err(kernel)
            },
        )?;
        self.procs[net].as_mut().unwrap().ui_frames = frames;
        self.procs[net].as_mut().unwrap().fs_frames = fs_frames;
        self.net = Some(net);
        self.net_signal = signal;
        if let Some(s) = self
            .services
            .iter_mut()
            .find(|s| s.which == crate::services::Which::Net)
            && s.restarts_pending
        {
            s.restarts_pending = false;
            s.restarts += 1;
            log::warn!("net started again ({} restarts)", s.restarts);
        }
        self.service_started(crate::services::Which::Net, net);
        self.reconnect_net()?;
        self.ready_restarted(net);
        // The cards' drivers: started now, or (net started again) connected to the new net.
        for i in 0..self.nic_cards.len() {
            let result = if self.nics[i].is_some() {
                self.connect_nic(i)
            } else {
                self.start_nic(i)
            };
            if let Err(e) = result {
                log::error!("nic{i}: cannot start: {e:?}");
            }
        }
        Ok(())
    }

    /// The page of requests and the disk region `blk` and `fs` share (ADR-48), made the first
    /// time either starts and kept for good: a restart of one must not take the other's data.
    /// The region is DMA memory (physically contiguous): 2 MiB, one large page; 512 KiB on
    /// headless builds (the disk is little used), small pages of one untyped piece.
    fn disk_shared(&mut self) -> Result<(Slot, Vec<Slot>), SpawnError> {
        if let Some(page) = self.blk_page {
            return Ok((page, self.disk_region.clone()));
        }
        let len = if cfg!(feature = "headless") {
            512 << 10
        } else {
            abi::DMA_SIZE
        };
        // No heap use inside res::with: room for every page.
        let mut frames = Vec::with_capacity(len / PAGE);
        let (page, pa) = res::with(|r| -> Result<(Slot, u64), SpawnError> {
            let page = r.alloc(ROOT, FrameObjectType::GRANULE.blueprint())?;
            vspace::map(r, ROOT, VSPACE.cap(), page, INIT_BLK_PAGE, Rights::RW)?;
            if len == LARGE {
                let frame = r.alloc(ROOT, FrameObjectType::LargePage.blueprint())?;
                frames.push(frame);
                return Ok((page, r.paddr(frame).ok_or(SpawnError::NoSuchProgram)?));
            }
            let bits = len.next_power_of_two().trailing_zeros() as usize;
            let ut = r.alloc(ROOT, ObjectBlueprint::Untyped { size_bits: bits })?;
            for _ in 0..len / PAGE {
                let frame = r.alloc_copy(ROOT)?;
                cap::<sel4::cap_type::Untyped>(ut)
                    .untyped_retype(
                        &FrameObjectType::GRANULE.blueprint(),
                        &sel4::init_thread::slot::CNODE
                            .cap()
                            .absolute_cptr_for_self(),
                        frame as usize,
                        1,
                    )
                    .map_err(kernel)?;
                frames.push(frame);
            }
            Ok((page, r.paddr(ut).ok_or(SpawnError::NoSuchProgram)?))
        })?;
        blk_page().dma_pa.store(pa, Ordering::Relaxed);
        blk_page().dma_len.store(len as u64, Ordering::Release);
        self.blk_page = Some(page);
        self.disk_region = frames;
        Ok((page, self.disk_region.clone()))
    }

    /// Starts the disk's driver (ADR-48): it takes the NVMe controller itself
    /// (`MAP_PCI`, `PCI_IRQ`); the page of requests at `abi::blk::PAGE_AT`, the disk region at
    /// `abi::DMA`; a handle to `devices` (the PCI list), the console.
    fn start_blk(&mut self) -> Result<(), SpawnError> {
        let (ui, devices) = (
            self.ui.ok_or(SpawnError::NoSuchProgram)?,
            self.devices.ok_or(SpawnError::NoSuchProgram)?,
        );
        let (ui_ep, ui_vspace) = self.procs[ui].as_ref().map(|p| (p.ep, p.vspace)).unwrap();
        let devices_ep = self.procs[devices].as_ref().unwrap().ep;
        let (page, region) = self.disk_shared()?;
        let side = self.free_window();
        let memory = self.memory_of(Kind::Blk);
        let mut console_frames = Vec::new();
        let blk = self.create(
            Kind::Blk,
            BLK,
            "blk",
            &["blk"],
            PRIO_BLK,
            None,
            (0, 0, 0),
            memory,
            |r, p| {
                let owner = owner_of(p.index);
                console_frames = console(r, p, ui, ui_ep, ui_vspace, (0, 0, false))?;
                p.mint(abi::CAP_DEVICES, devices_ep, ipc::badge(p.index as u64, 0))?;
                let ntfn = bind_notification(r, owner, p)?;
                p.copy(abi::CAP_NOTIFICATION, ntfn)?;
                map_copies(r, owner, p.vspace, &[page], abi::blk::PAGE_AT)?;
                // ADR-51: the controller goes through dmaguard; the disk region is
                // blk's data zone there.
                if let Some(g) = side {
                    open_window(r, p, g, abi::dmaguard::NVME)?;
                    let (pa, len) = (
                        blk_page().dma_pa.load(Ordering::Relaxed),
                        blk_page().dma_len.load(Ordering::Relaxed) as usize,
                    );
                    let step = len / region.len();
                    for (k, &frame) in region.iter().enumerate() {
                        guard_map(
                            r,
                            owner,
                            g,
                            frame,
                            abi::dmaguard::W_DATA + k * step,
                            Rights::RW,
                        )?;
                    }
                    let w = &guard_table().windows[g.window];
                    w.data_pa.store(pa, Ordering::Relaxed);
                    w.data_len.store(len as u64, Ordering::Release);
                }
                map_copies(r, owner, p.vspace, &region, abi::DMA)
            },
        )?;
        self.set_window(blk, side);
        self.procs[blk].as_mut().unwrap().ui_frames = console_frames;
        self.blk = Some(blk);
        self.service_started(crate::services::Which::Blk, blk);
        self.connect_blk()
    }

    /// `blk` and `fs` get send caps to each other's notification: `fs` rings the driver
    /// (requests), the driver signals `fs` (done, or ready after a restart).
    fn connect_blk(&mut self) -> Result<(), SpawnError> {
        let (Some(blk), Some(fs)) = (self.blk, self.fs) else {
            return Ok(());
        };
        let b = self.procs[blk].as_ref().unwrap();
        let f = self.procs[fs].as_ref().unwrap();
        let pairs = [
            (f.cnode, b.ntfn, abi::blk::NOTIFY_REQ),
            (b.cnode, f.ntfn, abi::blk::NOTIFY_DONE),
        ];
        for (cnode, ntfn, bit) in pairs {
            let ntfn = ntfn.ok_or(SpawnError::NoSuchProgram)?;
            let s = slot_in(cnode, S, abi::blk::CAP_PEER);
            let _ = s.delete();
            s.mint(&abs(ntfn), CapRights::write_only(), abi::NOTIFY_BADGE | bit)
                .map_err(kernel)?;
        }
        Ok(())
    }

    /// The page of input events `usb` and `ui` share (ADR-49), made the first time either starts
    /// and kept for good, so events and the ring's positions outlive a restart of either.
    fn hid_page(&mut self) -> Result<Slot, SpawnError> {
        if let Some(page) = self.hid_page {
            return Ok(page);
        }
        let page = res::with(|r| -> Result<Slot, SpawnError> {
            let page = r.alloc(ROOT, FrameObjectType::GRANULE.blueprint())?;
            vspace::map(r, ROOT, VSPACE.cap(), page, INIT_HID_PAGE, Rights::RW)?;
            Ok(page)
        })?;
        self.hid_page = Some(page);
        Ok(page)
    }

    /// ADR-51: the window table and the reports page, made once and kept.
    fn guard_pages(&mut self) -> Result<(Slot, Slot), SpawnError> {
        if let Some(pages) = self.guard_pages {
            return Ok(pages);
        }
        let pages = res::with(|r| -> Result<(Slot, Slot), SpawnError> {
            let table = r.alloc(ROOT, FrameObjectType::GRANULE.blueprint())?;
            vspace::map(r, ROOT, VSPACE.cap(), table, INIT_GUARD_TABLE, Rights::RW)?;
            let reports = r.alloc(ROOT, FrameObjectType::GRANULE.blueprint())?;
            vspace::map(
                r,
                ROOT,
                VSPACE.cap(),
                reports,
                INIT_GUARD_REPORTS,
                Rights::RW,
            )?;
            Ok((table, reports))
        })?;
        self.guard_pages = Some(pages);
        Ok(pages)
    }

    /// Starts `dmaguard` (ADR-51): the table read-only, the reports page, a send cap to init's
    /// notification. A new one knows no window: `service_ended` ends the drivers of the last.
    fn start_dmaguard(&mut self) -> Result<(), SpawnError> {
        let (table, reports) = self.guard_pages()?;
        let init_ntfn = self.init_ntfn.ok_or(SpawnError::NoSuchProgram)?;
        let memory = self.memory_of(Kind::Dmaguard);
        let guard = self.create(
            Kind::Dmaguard,
            DMAGUARD,
            "dmaguard",
            &["dmaguard"],
            PRIO_GUARD,
            None,
            (0, 0, 0),
            memory,
            |r, p| {
                let owner = owner_of(p.index);
                let ntfn = bind_notification(r, owner, p)?;
                p.copy(abi::CAP_NOTIFICATION, ntfn)?;
                let copy = r.alloc_copy(owner)?;
                abs(copy)
                    .copy(&abs(table), CapRights::read_only())
                    .map_err(kernel)?;
                vspace::map(r, owner, p.vspace, copy, abi::dmaguard::TABLE_AT, Rights::R)?;
                map_copies(r, owner, p.vspace, &[reports], abi::dmaguard::REPORTS_AT)?;
                let send = r.alloc_copy(owner)?;
                abs(send)
                    .mint(
                        &abs(init_ntfn),
                        CapRights::write_only(),
                        abi::NOTIFY_BADGE | abi::dmaguard::NOTIFY_REPORT,
                    )
                    .map_err(kernel)?;
                p.copy(abi::dmaguard::CAP_REPORT, send)
            },
        )?;
        let ep = self.procs[guard].as_ref().unwrap().ep;
        if let Some(old) = self.guard_call.take() {
            let _ = res::delete(old);
        }
        let call = res::with(|r| -> Result<Slot, SpawnError> {
            let call = r.alloc_copy(ROOT)?;
            abs(call)
                .mint(&abs(ep), CapRights::all(), ipc::badge(0, 1))
                .map_err(kernel)?;
            Ok(call)
        })?;
        self.guard_call = Some(call);
        self.guard = Some(guard);
        self.service_started(crate::services::Which::Dmaguard, guard);
        Ok(())
    }

    ///.6, 38.0 (test builds, `init::DMA_TEST`): a page of init's with a pattern; a
    /// driver (0 the first card's `nic`, 1 `blk`, 2 `usb`) is told to have its device reach
    /// it, which dmaguard must refuse.
    #[cfg(feature = "selftest")]
    fn dma_test(&mut self, target: u64) -> Result<(), SpawnError> {
        let card = (0..self.nics.len()).find(|&i| self.nics[i].is_some());
        let driver = match target {
            0 => card.and_then(|i| self.nics[i]),
            1 => self.blk,
            2 => self.usb,
            _ => None,
        }
        .ok_or(SpawnError::NoSuchProgram)?;
        let ntfn = self.procs[driver]
            .as_ref()
            .and_then(|p| p.ntfn)
            .ok_or(SpawnError::NoSuchProgram)?;
        let (victim, pa) = res::with(|r| -> Result<(Slot, u64), SpawnError> {
            let frame = r.alloc(ROOT, FrameObjectType::GRANULE.blueprint())?;
            Ok((frame, r.paddr(frame).ok_or(SpawnError::NoSuchProgram)?))
        })?;
        let sum = on_device_page(victim, |va| {
            for k in 0..PAGE / 8 {
                // SAFETY: the victim page, mapped at `va` for this call.
                unsafe {
                    ((va + 8 * k) as *mut u64).write_volatile(0x9e37_79b9_7f4a_7c15 ^ k as u64)
                };
            }
            page_sum(va)
        })?;
        match (target, card) {
            (0, Some(i)) => on_device_page(self.nic_regions[i][0], |va| {
                // SAFETY: the card's NicPage (the region's first page); all atomics.
                unsafe { &*(va as *const abi::NicPage) }
                    .attack
                    .store(pa, Ordering::Release)
            })?,
            (1, _) => blk_page().attack.store(pa, Ordering::Release),
            _ => hid_page().attack.store(pa, Ordering::Release),
        }
        res::with(|r| -> Result<(), SpawnError> {
            let send = r.alloc_copy(ROOT)?;
            abs(send)
                .mint(
                    &abs(ntfn),
                    CapRights::write_only(),
                    abi::NOTIFY_BADGE | abi::NOTIFY_ATTACK,
                )
                .map_err(kernel)?;
            cap::<sel4::cap_type::Notification>(send).signal();
            r.free(send)?;
            Ok(())
        })?;
        self.dma_victim = Some((victim, sum));
        Ok(())
    }

    /// `init::DMA_CHECK`: whether the victim page is as `dma_test` left it; frees it.
    #[cfg(feature = "selftest")]
    fn dma_check(&mut self) -> bool {
        let Some((victim, sum)) = self.dma_victim.take() else {
            return false;
        };
        let now = on_device_page(victim, page_sum).ok();
        let _ = res::with(|r| r.free(victim));
        now == Some(sum)
    }

    fn guard_ended(&mut self) {
        self.guard = None;
    }

    /// A free window, for a driver about to be built (`open_window`).
    fn free_window(&self) -> Option<GuardSide> {
        let g = self.guard?;
        let gp = self.procs[g].as_ref()?;
        let window = (0..abi::dmaguard::DRIVERS)
            .find(|&w| guard_table().windows[w].client.load(Ordering::Acquire) == 0)?;
        Some(GuardSide {
            ep: gp.ep,
            vspace: gp.vspace,
            owner: owner_of(g),
            window,
        })
    }

    /// Process `index`'s window, for mapping more of it into `dmaguard`.
    fn guard_side(&self, index: usize) -> Option<GuardSide> {
        let window = self.procs[index].as_ref()?.window?;
        let g = self.guard?;
        let gp = self.procs[g].as_ref()?;
        Some(GuardSide {
            ep: gp.ep,
            vspace: gp.vspace,
            owner: owner_of(g),
            window,
        })
    }

    /// Process `index` drives a device through window `side` (if any) of the current
    /// `dmaguard`.
    fn set_window(&mut self, index: usize, side: Option<GuardSide>) {
        let guard_pid = self
            .guard
            .and_then(|g| self.procs[g].as_ref())
            .map_or(0, |g| g.pid);
        let p = self.procs[index].as_mut().unwrap();
        (p.window, p.window_guard) = (side.map(|g| g.window), guard_pid);
    }

    /// Window `w`'s driver ends. The table says so first (`dmaguard` refuses its requests from
    /// then on), then `DROP` waits for any request of it `dmaguard` is still handling; its
    /// frames, and their mappings in `dmaguard`, go with the driver afterwards. A window a
    /// previous `dmaguard` opened needs no `DROP` (it went with that one).
    fn drop_window(&mut self, w: usize, opened_by: Pid) {
        let t = &guard_table().windows[w];
        t.client.store(0, Ordering::Release);
        let current = self
            .guard
            .and_then(|g| self.procs[g].as_ref())
            .map(|g| g.pid);
        if let (Some(pid), Some(call)) = (current, self.guard_call)
            && pid == opened_by
        {
            let (label, words) = Request {
                op: Op::Control,
                handle: abi::dmaguard::DROP,
                offset: w as u64,
                len: 0,
            }
            .encode();
            cap::<sel4::cap_type::Endpoint>(call)
                .call_with_mrs(sel4::MessageInfo::new(label, 0, 0, words.len()), words);
        }
        for b in 0..abi::dmaguard::BARS {
            t.bar_pa[b].store(0, Ordering::Relaxed);
            t.bar_len[b].store(0, Ordering::Relaxed);
        }
        t.config.store(0, Ordering::Relaxed);
        t.data_len.store(0, Ordering::Relaxed);
    }

    /// `dmaguard` refused a driver's request (`NOTIFY_REPORT`): the driver ends, and starts
    /// again as after a crash.
    fn guard_reports(&mut self) {
        const WHAT: [&str; 4] = [
            "a buffer outside its zone",
            "not one of its control objects",
            "a kind not allowed",
            "a field out of range",
        ];
        let rp = guard_reports();
        loop {
            let tail = rp.tail.load(Ordering::Relaxed);
            if tail == rp.head.load(Ordering::Acquire) {
                break;
            }
            let rec = &rp.records[tail as usize % abi::dmaguard::REPORTS];
            let (w, what, value) = (
                rec.window.load(Ordering::Relaxed) as usize,
                rec.what.load(Ordering::Relaxed) as usize,
                rec.value.load(Ordering::Relaxed),
            );
            rp.tail.store(tail.wrapping_add(1), Ordering::Release);
            let Some(i) = (0..self.procs.len())
                .find(|&i| self.procs[i].as_ref().is_some_and(|p| p.window == Some(w)))
            else {
                continue;
            };
            let p = self.procs[i].as_ref().unwrap();
            log::warn!(
                "dmaguard: pid {} ({}): DMA request refused ({}, {value:#x}); killed",
                p.pid,
                p.name(),
                WHAT.get(what).copied().unwrap_or("?")
            );
            self.end(i, abi::init::KILLED);
        }
    }

    /// Starts `usb` (ADR-49): the console, a handle to `devices` (the PCI list,
    /// sleeps, its alarm), the controller itself (`MAP_PCI`, `PCI_IRQ`, `DMA_ALLOC`), and the
    /// `HidPage` at `abi::usb::PAGE_AT`.
    fn start_usb(&mut self) -> Result<(), SpawnError> {
        let (ui, devices) = (
            self.ui.ok_or(SpawnError::NoSuchProgram)?,
            self.devices.ok_or(SpawnError::NoSuchProgram)?,
        );
        let (ui_ep, ui_vspace) = self.procs[ui].as_ref().map(|p| (p.ep, p.vspace)).unwrap();
        let devices_ep = self.procs[devices].as_ref().unwrap().ep;
        let page = self.hid_page()?;
        let memory = self.memory_of(Kind::Usb);
        let mut console_frames = Vec::new();
        if let Some(old) = self.usb_signal.take() {
            let _ = res::delete(old); // its notification died with the old usb
        }
        let mut signal = None;
        let side = self.free_window();
        let usb = self.create(
            Kind::Usb,
            USB,
            "usb",
            &["usb"],
            PRIO_USB,
            None,
            (0, 0, 0),
            memory,
            |r, p| {
                let owner = owner_of(p.index);
                console_frames = console(r, p, ui, ui_ep, ui_vspace, (0, 0, false))?;
                p.mint(abi::CAP_DEVICES, devices_ep, ipc::badge(p.index as u64, 0))?;
                let ntfn = bind_notification(r, owner, p)?;
                p.copy(abi::CAP_NOTIFICATION, ntfn)?;
                let send = r.alloc_copy(ROOT)?;
                abs(send)
                    .mint(
                        &abs(ntfn),
                        CapRights::write_only(),
                        abi::NOTIFY_BADGE | abi::NOTIFY_CLIENTS,
                    )
                    .map_err(kernel)?;
                signal = Some(send);
                // ADR-51: the controller goes through dmaguard.
                if let Some(g) = side {
                    open_window(r, p, g, abi::dmaguard::XHCI)?;
                }
                map_copies(r, owner, p.vspace, &[page], abi::usb::PAGE_AT)
            },
        )?;
        self.set_window(usb, side);
        self.procs[usb].as_mut().unwrap().ui_frames = console_frames;
        self.usb = Some(usb);
        self.usb_signal = signal;
        let which = crate::services::Which::Usb;
        if let Some(s) = self.services.iter_mut().find(|s| s.which == which) {
            s.present = true;
        }
        self.service_started(which, usb);
        // Programs' ready caps, for transfers that end (ADR-50); none yet at boot.
        self.ready_restarted(usb);
        self.connect_usb()?;
        // Programs connected to the one before (USB pipes): their handles and sessions again.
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

    /// Program `j` gets a handle to `usb` at `CAP_USB` and its session at `SHM_USB`, made the
    /// first time (`init::USB_CONNECT`) and mapped again into a new `usb`.
    fn usb_session(&mut self, j: usize) -> Result<(), SpawnError> {
        let usb = self.usb.ok_or(SpawnError::NoSuchProgram)?;
        let (usb_ep, usb_vspace) = self.procs[usb].as_ref().map(|p| (p.ep, p.vspace)).unwrap();
        let p = self.procs[j].as_ref().ok_or(SpawnError::NoSuchProgram)?;
        let slot = slot_in(p.cnode, p.cnode_bits, abi::CAP_USB);
        let _ = slot.delete();
        slot.mint(
            &abs(usb_ep),
            CapRights::new(true, false, false, true),
            p.client_badge(j),
        )
        .map_err(kernel)?;
        let at = abi::SESSIONS + j * abi::SESSION_STRIDE;
        let (old, vspace) = (p.usb_frames.clone(), p.vspace);
        let frames = res::with(|r| -> Result<Vec<Slot>, SpawnError> {
            if old.is_empty() {
                return share(
                    r,
                    owner_of(j),
                    cap(vspace),
                    abi::SHM_USB,
                    owner_of(usb),
                    cap(usb_vspace),
                    at,
                    abi::SHM_USB_SIZE,
                );
            }
            for (k, &frame) in old.iter().enumerate() {
                let copy = r.alloc_copy(owner_of(j))?;
                abs(copy)
                    .copy(&abs(frame), CapRights::all())
                    .map_err(kernel)?;
                let to = at + k * PAGE;
                vspace::map(r, owner_of(usb), cap(usb_vspace), copy, to, Rights::RW)?;
            }
            Ok(old)
        })?;
        self.procs[j].as_mut().unwrap().usb_frames = frames;
        Ok(())
    }

    /// `usb` gets a send cap to `ui`'s notification (input events), and `devices` one to
    /// `usb`'s (its alarm). Again after any of the three starts again.
    fn connect_usb(&mut self) -> Result<(), SpawnError> {
        let Some(usb) = self.usb else {
            return Ok(());
        };
        let u = self.procs[usb].as_ref().unwrap();
        let (usb_cnode, usb_ntfn) = (u.cnode, u.ntfn.ok_or(SpawnError::NoSuchProgram)?);
        let mut pairs = Vec::new();
        if let Some(ui) = self.ui
            && let Some(ntfn) = self.procs[ui].as_ref().unwrap().ntfn
        {
            pairs.push((usb_cnode, abi::usb::CAP_UI, ntfn, abi::NOTIFY_USB));
        }
        if let Some(devices) = self.devices {
            let cnode = self.procs[devices].as_ref().unwrap().cnode;
            pairs.push((cnode, abi::CAP_USB_ALARM, usb_ntfn, abi::NOTIFY_TIMER));
        }
        for (cnode, slot, ntfn, bit) in pairs {
            let s = slot_in(cnode, S, slot);
            let _ = s.delete();
            s.mint(&abs(ntfn), CapRights::write_only(), abi::NOTIFY_BADGE | bit)
                .map_err(kernel)?;
        }
        Ok(())
    }

    /// Starts card `i`'s driver: the card's PCI function as argument, its shared region at
    /// `abi::nic::REGION`, a handle to `devices` (the PCI list), the console.
    fn start_nic(&mut self, i: usize) -> Result<(), SpawnError> {
        let (ui, devices) = (
            self.ui.ok_or(SpawnError::NoSuchProgram)?,
            self.devices.ok_or(SpawnError::NoSuchProgram)?,
        );
        let (ui_ep, ui_vspace) = self.procs[ui].as_ref().map(|p| (p.ep, p.vspace)).unwrap();
        let devices_ep = self.procs[devices].as_ref().unwrap().ep;
        let card = self.nic_cards[i];
        let bus = match card {
            NicCard::Pci(bdf) => alloc::format!("pci={bdf:x}"),
            NicCard::Mmio { pa, .. } => alloc::format!("mmio={pa:x}"),
        };
        let frames = self.nic_regions[i].clone();
        let memory = self.memory_of(Kind::Nic(i as u8));
        let mut console_frames = Vec::new();
        let side = self.free_window();
        let class = match card {
            NicCard::Pci(_) => abi::dmaguard::VIRTIO_PCI,
            NicCard::Mmio { .. } => abi::dmaguard::VIRTIO_MMIO,
        };
        let nic = self.create(
            Kind::Nic(i as u8),
            NIC,
            "nic",
            &["nic", &bus],
            PRIO_NIC,
            None,
            (0, 0, 0),
            memory,
            |r, p| {
                let owner = owner_of(p.index);
                console_frames = console(r, p, ui, ui_ep, ui_vspace, (0, 0, false))?;
                p.mint(abi::CAP_DEVICES, devices_ep, ipc::badge(p.index as u64, 0))?;
                let ntfn = bind_notification(r, owner, p)?;
                p.copy(abi::CAP_NOTIFICATION, ntfn)?;
                map_copies(r, owner, p.vspace, &frames, abi::nic::REGION)?;
                // ADR-51: the card goes through dmaguard.
                if let Some(g) = side {
                    open_window(r, p, g, class)?;
                }
                if let NicCard::Mmio { pa, page, irq, .. } = card {
                    // Its registers, and its interrupt line (one per transport, not shared).
                    let regs = r.alloc_copy(owner)?;
                    abs(regs)
                        .copy(&abs(page), CapRights::all())
                        .map_err(kernel)?;
                    let rights = if side.is_some() {
                        Rights::DeviceRO
                    } else {
                        Rights::Device
                    };
                    vspace::map(r, owner, p.vspace, regs, abi::nic::MMIO, rights)?;
                    if let Some(g) = side {
                        use abi::dmaguard as d;
                        guard_map(
                            r,
                            owner,
                            g,
                            page,
                            d::W_BAR + d::BAR_MMIO * d::BAR_SPAN,
                            Rights::Device,
                        )?;
                        let w = &guard_table().windows[g.window];
                        // The transport's own address: its registers start there in the page.
                        w.bar_pa[d::BAR_MMIO].store(pa, Ordering::Relaxed);
                        w.bar_len[d::BAR_MMIO].store(PAGE as u64, Ordering::Release);
                    }
                    let send = r.alloc_copy(owner)?;
                    abs(send)
                        .mint(
                            &abs(ntfn),
                            CapRights::write_only(),
                            abi::NOTIFY_BADGE | abi::NOTIFY_IRQ,
                        )
                        .map_err(kernel)?;
                    cap::<sel4::cap_type::IrqHandler>(irq)
                        .irq_handler_set_notification(cap(send))
                        .map_err(kernel)?;
                    p.copy(abi::CAP_IRQ, irq)?;
                    // A line left masked by a driver that ended before acknowledging it.
                    let _ = cap::<sel4::cap_type::IrqHandler>(irq).irq_handler_ack();
                }
                Ok(())
            },
        )?;
        self.procs[nic].as_mut().unwrap().ui_frames = console_frames;
        self.set_window(nic, side);
        self.nics[i] = Some(nic);
        let which = crate::services::Which::Nic(i as u8);
        if let Some(s) = self.services.iter_mut().find(|s| s.which == which) {
            s.present = true;
        }
        self.service_started(which, nic);
        self.connect_nic(i)
    }

    /// Card `i`'s `nic` and `net` get send caps to each other's notification: `net` rings the
    /// driver (frames to send), the driver signals `net` (frames in, link change).
    fn connect_nic(&mut self, i: usize) -> Result<(), SpawnError> {
        let (Some(nic), Some(net)) = (self.nics[i], self.net) else {
            return Ok(());
        };
        let n = self.procs[nic].as_ref().unwrap();
        let t = self.procs[net].as_ref().unwrap();
        let pairs = [
            (
                t.cnode,
                abi::nic::CAP_FIRST + i,
                n.ntfn,
                abi::nic::NOTIFY_TX,
            ),
            (
                n.cnode,
                abi::nic::CAP_NET,
                t.ntfn,
                abi::nic::NOTIFY_FIRST << i,
            ),
        ];
        for (cnode, slot, ntfn, bit) in pairs {
            let ntfn = ntfn.ok_or(SpawnError::NoSuchProgram)?;
            let s = slot_in(cnode, S, slot);
            let _ = s.delete();
            s.mint(&abs(ntfn), CapRights::write_only(), abi::NOTIFY_BADGE | bit)
                .map_err(kernel)?;
        }
        Ok(())
    }

    /// Every program gets a handle to the (new) `net` and a session with it: the frames it had
    /// with the old one, or new ones if it started while `net` was not running.
    fn reconnect_net(&mut self) -> Result<(), SpawnError> {
        let net = self.net.ok_or(SpawnError::NoSuchProgram)?;
        let (net_ep, net_vspace) = self.procs[net].as_ref().map(|p| (p.ep, p.vspace)).unwrap();
        let programs: Vec<usize> = (0..self.procs.len())
            .filter(|&j| {
                self.procs[j]
                    .as_ref()
                    .is_some_and(|p| p.kind == Kind::Program)
            })
            .collect();
        for j in programs {
            let p = self.procs[j].as_ref().unwrap();
            let slot = slot_in(p.cnode, p.cnode_bits, abi::CAP_NET);
            let _ = slot.delete();
            slot.mint(
                &abs(net_ep),
                CapRights::new(true, false, false, true),
                p.client_badge(j),
            )
            .map_err(kernel)?;
            let at = abi::SESSIONS + j * abi::SESSION_STRIDE;
            let (old, vspace) = (p.net_frames.clone(), p.vspace);
            let frames = res::with(|r| -> Result<Vec<Slot>, SpawnError> {
                if old.is_empty() {
                    return share(
                        r,
                        owner_of(j),
                        cap(vspace),
                        abi::SHM_NET,
                        owner_of(net),
                        cap(net_vspace),
                        at,
                        abi::SHM_NET_SIZE,
                    );
                }
                for (k, &frame) in old.iter().enumerate() {
                    let copy = r.alloc_copy(owner_of(j))?;
                    abs(copy)
                        .copy(&abs(frame), CapRights::all())
                        .map_err(kernel)?;
                    vspace::map(
                        r,
                        owner_of(net),
                        cap(net_vspace),
                        copy,
                        at + k * PAGE,
                        Rights::RW,
                    )?;
                }
                Ok(old)
            })?;
            self.procs[j].as_mut().unwrap().net_frames = frames;
        }
        Ok(())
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
    fn cpu_of(&self, kind: Kind) -> Option<(u64, u64)> {
        use crate::services::Which;
        let which = match kind {
            Kind::Ui => Which::Ui,
            Kind::Devices => Which::Devices,
            Kind::Fs => Which::Fs,
            Kind::Net => Which::Net,
            Kind::Nic(i) => Which::Nic(i),
            Kind::Blk => Which::Blk,
            Kind::Usb => Which::Usb,
            Kind::Dmaguard => Which::Dmaguard,
            Kind::Program => return None,
        };
        let s = self.services.iter().find(|s| s.which == which)?;
        s.cpu.map(|(b, p)| (b as u64, p as u64))
    }

    fn memory_of(&self, kind: Kind) -> u64 {
        use crate::services::Which;
        let which = match kind {
            Kind::Ui => Which::Ui,
            Kind::Devices => Which::Devices,
            Kind::Fs => Which::Fs,
            Kind::Net => Which::Net,
            Kind::Nic(i) => Which::Nic(i),
            Kind::Blk => Which::Blk,
            Kind::Usb => Which::Usb,
            Kind::Dmaguard => Which::Dmaguard,
            Kind::Program => Which::Login,
        };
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
    fn service_started(&mut self, which: crate::services::Which, index: usize) {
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
            // Its drivers' windows went with it: they end, and start again with new ones.
            Which::Dmaguard => {
                self.restart_service(which);
                let mut guarded: Vec<usize> = (0..self.procs.len())
                    .filter(|&j| self.procs[j].as_ref().is_some_and(|p| p.window.is_some()))
                    .collect();
                // `ui` last: the drivers start again through it (desktop: ramfb is guarded).
                guarded
                    .sort_by_key(|&j| self.procs[j].as_ref().is_some_and(|p| p.kind == Kind::Ui));
                for j in guarded {
                    self.end(j, abi::init::KILLED);
                }
            }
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
            Which::Ui => self.start_ui(),
            Which::Devices => self.start_devices(),
            Which::Fs => self.start_fs().and_then(|()| {
                self.reconnect_fs()?;
                if let Some(fs) = self.fs {
                    self.ready_restarted(fs);
                }
                Ok(())
            }),
            Which::Login => self.start_leader(self.leader_args).map(drop),
            Which::Nic(i) => self.start_nic(i as usize),
            Which::Blk => self.start_blk(),
            Which::Usb => self.start_usb(),
            Which::Dmaguard => self.start_dmaguard(),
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
            Priority::Focus as u8,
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
        let lines = self.pci_lines.iter().filter_map(|l| l.held_until);
        let waits = self.waiters.iter().filter_map(|w| w.due);
        let Some(deadline) = self.svcmgr_due.into_iter().chain(lines).chain(waits).min() else {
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
        // Storming lines held back long enough: acknowledged now (fire again if still up).
        for (line, l) in self.pci_lines.iter_mut().enumerate() {
            if l.held_until.is_some_and(|t| t <= now) {
                l.held_until = None;
                if let Some(irq) = self.pci_irqs[line] {
                    let _ = cap::<sel4::cap_type::IrqHandler>(irq).irq_handler_ack();
                }
            }
        }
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

    /// After `ui` was started again: every process with a console gets handles to the new `ui`
    /// and its console session frames are shared with it.
    fn reconnect_ui(&mut self) -> Result<(), SpawnError> {
        let ui = self.ui.ok_or(SpawnError::NoSuchProgram)?;
        let (ui_ep, ui_vspace) = self.procs[ui].as_ref().map(|p| (p.ep, p.vspace)).unwrap();
        for (j, p) in self.procs.iter().enumerate() {
            let Some(p) = p.as_ref().filter(|p| !p.ui_frames.is_empty()) else {
                continue;
            };
            for (slot, h) in [
                (abi::CAP_STDIN, 0),
                (abi::CAP_STDOUT, 1),
                (abi::CAP_STDERR, 2),
            ] {
                let s = slot_in(p.cnode, p.cnode_bits, slot);
                let _ = s.delete();
                s.mint(
                    &abs(ui_ep),
                    CapRights::new(true, false, false, true),
                    console_badge(j as u64, h, (p.uid, p.tty, p.session)),
                )
                .map_err(kernel)?;
            }
            let at = abi::SESSIONS + j * abi::SESSION_STRIDE;
            res::with(|r| -> Result<(), SpawnError> {
                for (k, &frame) in p.ui_frames.iter().enumerate() {
                    let copy = r.alloc_copy(owner_of(j))?;
                    abs(copy)
                        .copy(&abs(frame), CapRights::all())
                        .map_err(kernel)?;
                    vspace::map(
                        r,
                        owner_of(ui),
                        cap(ui_vspace),
                        copy,
                        at + k * PAGE,
                        Rights::RW,
                    )?;
                }
                Ok(())
            })?;
        }
        for (tty, fg) in self.foreground.into_iter().enumerate() {
            self.set_foreground(tty, fg);
        }
        Ok(())
    }

    /// After `devices` was started again: every program and `fs` get handles to it.
    fn reconnect_devices(&mut self) -> Result<(), SpawnError> {
        let devices = self.devices.ok_or(SpawnError::NoSuchProgram)?;
        let ep = self.procs[devices].as_ref().unwrap().ep;
        for (j, p) in self.procs.iter().enumerate() {
            let Some(p) = p.as_ref().filter(|p| {
                matches!(
                    p.kind,
                    Kind::Program | Kind::Fs | Kind::Net | Kind::Nic(_) | Kind::Blk | Kind::Usb
                )
            }) else {
                continue;
            };
            let s = slot_in(p.cnode, p.cnode_bits, abi::CAP_DEVICES);
            let _ = s.delete();
            s.mint(
                &abs(ep),
                CapRights::new(true, false, false, true),
                p.client_badge(j),
            )
            .map_err(kernel)?;
        }
        Ok(())
    }

    /// After `fs` was started again: every running program gets a handle to the new `fs`, and
    /// its session frames are shared with it.
    fn reconnect_fs(&mut self) -> Result<(), SpawnError> {
        let fs = self.fs.ok_or(SpawnError::NoSuchProgram)?;
        let (fs_ep, fs_vspace) = self.procs[fs].as_ref().map(|p| (p.ep, p.vspace)).unwrap();
        for (j, p) in self.procs.iter().enumerate() {
            let Some(p) = p
                .as_ref()
                .filter(|p| matches!(p.kind, Kind::Program | Kind::Net))
            else {
                continue;
            };
            let slot = slot_in(p.cnode, p.cnode_bits, abi::CAP_FS);
            let _ = slot.delete();
            // The uid goes with it, as at spawn (ADR-23).
            slot.mint(
                &abs(fs_ep),
                CapRights::new(true, false, false, true),
                p.client_badge(j),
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
    fn ready_restarted(&self, server: usize) {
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
        let bits = if kind == Kind::Program {
            abi::CNODE_BITS
        } else {
            abi::SERVER_CNODE_BITS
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
        cap::<sel4::cap_type::Tcb>(b.tcb)
            .tcb_resume()
            .expect("start process");
        if self.dev_page.is_some()
            && let Some(slot) = dev_page().black_box.get(index)
        {
            let mut head = [0u8; 8];
            let n = name.len().min(8);
            head[..n].copy_from_slice(&name.as_bytes()[..n]);
            let tcb = res::with(|r| r.paddr(b.tcb)).unwrap_or(0);
            slot[0].store(u64::from_le_bytes(head), Ordering::Relaxed);
            slot[1].store(pid, Ordering::Relaxed);
            slot[2].store(tcb, Ordering::Release);
        }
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
            passive: false,
            vspace: b.vspace_slot,
            ep: b.ep,
            cnode: b.cnode,
            cnode_bits: b.cnode_bits,
            ready: b.ready,
            ntfn: b.ntfn,
            replies: b.replies,
            mmio_next: abi::MMIO,
            fs_frames: Vec::new(),
            net_frames: Vec::new(),
            usb_frames: Vec::new(),
            pci: Vec::new(),
            window: None,
            window_guard: 0,
            ui_frames: Vec::new(),
            exec_frames: Vec::new(),
            exec_piece: None,
            exec_large: false,
            scratch_frames: Vec::new(),
            code_frames: Vec::new(),
            code_sealed: false,
            replaced_by: None,
            display: Vec::new(),
            uid: ids.0,
            gid: ids.1,
            ruid: ids.2,
            brk: abi::HEAP_BASE,
            heap: Vec::new(),
            priority,
            parent,
            leader: false,
            tty: 0,
            session: false,
            daemon: false,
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
    fn end(&mut self, index: usize, code: i64) {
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
        // ADR-51: its window first, while the device may still reach memory:
        // dmaguard may tidy up through it (NVMe: the I/O queues deleted).
        if let Some(w) = p.window {
            self.drop_window(w, p.window_guard);
        }
        // Its devices stop before its memory is freed: no more DMA into frames that go to
        // others next (a NIC keeps receiving), and no interrupt nobody will clear.
        for &bdf in &p.pci {
            let _ = self.pci_command(bdf, INTX_DISABLE, BUS_MASTER);
        }
        // Its IRQ send caps are freed with it (owned by it). A shared line it had not
        // finished with must not stay masked.
        for line in 0..4 {
            for k in 0..8 {
                if self.pci_lines[line].holders[k].is_some_and(|(h, _)| h == index) {
                    self.pci_lines[line].holders[k] = None;
                    self.pci_done(line, k);
                }
            }
        }
        // A virtio-mmio card has no bus-master bit: a reset (status 0) stops its DMA.
        if let Kind::Nic(i) = p.kind
            && let Some(&NicCard::Mmio { pa, page, .. }) = self.nic_cards.get(i as usize)
        {
            let off = pa as usize & (PAGE - 1);
            // SAFETY: the page holds the transport; Status is a 32-bit register at 0x70.
            let reset = |va: usize| unsafe { ((va + off + 0x70) as *mut u32).write_volatile(0) };
            let _ = on_device_page(page, reset);
        }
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
        };
        match p.kind {
            Kind::Program => self.client_ended(index),
            Kind::Ui => self.ui = None,
            Kind::Devices => {
                self.devices = None;
                self.devices_ready = false;
            }
            Kind::Net => self.net = None,
            // It has no clients; net keeps its frames' region and goes on without the card.
            Kind::Nic(i) => self.nics[i as usize] = None,
            // fs keeps its requests in the page; the next blk sends them again.
            Kind::Blk => self.blk = None,
            // ui keeps the events already in the page; the next usb finds the devices again.
            Kind::Usb => self.usb = None,
            Kind::Dmaguard => self.guard_ended(),
            Kind::Fs => self.fs = None,
        }
        if let Some(which) = which {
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
            // init's own notification: a shared PCIe line, or devices' restart timer.
            for line in 0..4 {
                if badge & (abi::NOTIFY_PCI_LINE0 << line) != 0 {
                    let l = &mut self.pci_lines[line];
                    for (k, holder) in l.holders.iter().enumerate() {
                        if let Some((_, send)) = holder {
                            l.pending |= 1 << k;
                            cap::<sel4::cap_type::Notification>(*send).signal();
                        }
                    }
                }
                for k in 0..8 {
                    if badge & (abi::NOTIFY_PCI_ACK0 << (8 * line + k)) != 0 {
                        self.pci_done(line, k);
                    }
                }
            }
            if badge & abi::NOTIFY_TIMER != 0 {
                self.timer_fired();
            }
            if badge & abi::dmaguard::NOTIFY_REPORT != 0 {
                self.guard_reports();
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
            abi::init::FRAMEBUFFER if Some(index) == self.ui => {
                match self.framebuffer(index, req.offset as usize) {
                    Ok(pa) => Response::ok(pa),
                    Err(e) => Response::err(e.status()),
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
                match self.give_ui_devices() {
                    Ok(()) => Response::ok(0),
                    Err(e) => Response::err(e.status()),
                }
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
                        self.start_net(image)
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
            abi::init::SCRATCH => match self.scratch(index, req.offset as usize) {
                Ok(()) => Response::ok(0),
                Err(e) => Response::err(e.status()),
            },
            abi::init::CODE => match self.code(index, req.offset as usize) {
                Ok(()) => Response::ok(0),
                Err(e) => Response::err(e.status()),
            },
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
                    match self.usb_session(index) {
                        Ok(()) => Response::ok(0),
                        Err(e) => Response::err(e.status()),
                    }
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
                let (free, reserved, slots) =
                    res::with(|r| (r.ram_free(), r.reserved_ram(), r.slots_free()));
                let info = abi::MemInfo {
                    total: self.total_ram,
                    free,
                    programs_free: free.saturating_sub(reserved),
                    slots_free: slots as u64,
                    small_fallbacks: SMALL_FALLBACKS.load(core::sync::atomic::Ordering::Relaxed),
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
            abi::init::GROW => match self.grow(index, req.offset as usize) {
                0 => Response::err(Status::NoMemory),
                start => Response::ok(start as u64),
            },
            // ADR-51, test builds: the "bad driver".
            #[cfg(feature = "selftest")]
            abi::init::DMA_TEST if p.uid == 0 => match self.dma_test(req.offset) {
                Ok(()) => Response::ok(0),
                Err(_) => Response::err(Status::NotFound),
            },
            #[cfg(feature = "selftest")]
            abi::init::DMA_CHECK if p.uid == 0 => Response::ok(self.dma_check() as u64),
            // A process may end its own user's programs; root, any program.
            abi::init::KILL => match self.find(req.offset) {
                Some(i)
                    if self.procs[i].as_ref().is_some_and(|t| {
                        // Test builds (every service, for `chaos`):
                        // root may also end a service or driver, as a crash.
                        let driver =
                            cfg!(feature = "selftest") && p.uid == 0 && t.kind != Kind::Program;
                        driver || t.kind == Kind::Program && (p.uid == 0 || t.uid == p.uid)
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
                let prio = p.priority;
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

    /// The process table as `ProcInfo` records in `index`'s session page; returns their number.
    /// `MAP_PCI`: reads the BAR from the function's configuration page (through a short-lived
    /// copy of the ECAM page `devices` holds), then maps its registers into the caller.
    fn map_pci(&mut self, index: usize, arg: u64) -> Result<usize, SpawnError> {
        let (bdf, bar) = ((arg & 0xff) as usize, (arg >> 8) as usize);
        let page = *self.ecam.get(bdf).ok_or(SpawnError::NoSuchProgram)?;
        // ADR-51: a driver with a window maps its registers read-only; dmaguard
        // maps them read-write in the window and writes for it.
        let side = self.guard_side(index);
        let rights = if side.is_some() {
            Rights::DeviceRO
        } else {
            Rights::Device
        };
        // Its driver: DMA allowed again (stopped when a previous driver ended); INTx comes
        // back on when it takes its line (`PCI_IRQ`).
        if !self.procs[index].as_ref().unwrap().pci.contains(&bdf) {
            self.procs[index].as_mut().unwrap().pci.push(bdf);
            self.pci_command(bdf, BUS_MASTER, 0)?;
        }
        if bar == abi::init::PCI_CONFIG_BAR as usize {
            // The function's configuration page, for drivers that find their registers through
            // PCI capabilities (virtio).
            let p = self.procs[index].as_ref().unwrap();
            let (owner, vspace, va) = (owner_of(index), p.vspace, p.mmio_next);
            res::with(|r| -> Result<(), SpawnError> {
                let copy = r.alloc_copy(owner)?;
                abs(copy)
                    .copy(&abs(page), CapRights::all())
                    .map_err(kernel)?;
                vspace::map(r, owner, cap(vspace), copy, va, rights)?;
                if let Some(g) = side.filter(|g| {
                    guard_table().windows[g.window]
                        .config
                        .load(Ordering::Relaxed)
                        == 0
                }) {
                    guard_map(r, owner, g, page, abi::dmaguard::W_CONFIG, Rights::Device)?;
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
        if paddr == 0 || len == 0 || side.is_some() && len > abi::dmaguard::BAR_SPAN as u64 {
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
                vspace::map(r, owner, cap(vspace), frame, va + off, rights)?;
                if let Some(g) = side {
                    use abi::dmaguard as d;
                    guard_map(
                        r,
                        owner,
                        g,
                        frame,
                        d::W_BAR + bar * d::BAR_SPAN + off,
                        Rights::Device,
                    )?;
                }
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
    /// that ends may leave its device asserting a line it shares with others, which nobody
    /// would then clear, ADR-24) and `BUS_MASTER` (DMA).
    fn pci_command(&self, bdf: usize, set: u16, clear: u16) -> Result<(), SpawnError> {
        let page = *self.ecam.get(bdf).ok_or(SpawnError::NoSuchProgram)?;
        res::with(|r| -> Result<(), SpawnError> {
            let copy = r.alloc_copy(ROOT)?;
            abs(copy)
                .copy(&abs(page), CapRights::all())
                .map_err(kernel)?;
            vspace::map(r, ROOT, VSPACE.cap(), copy, SCRATCH, Rights::Device)?;
            let command = (SCRATCH + 4) as *mut u16;
            // SAFETY: SCRATCH maps the function's configuration page; the command register is
            // 16 bits at offset 4.
            unsafe {
                let v = command.read_volatile();
                command.write_volatile(v & !clear | set);
            }
            cap::<sel4::cap_type::UnspecifiedPage>(copy)
                .frame_unmap()
                .map_err(kernel)?;
            r.free(copy)?;
            Ok(())
        })
    }

    /// `PCI_IRQ`: INTx line `spi` for the caller (its `CAP_IRQ`, signals with `NOTIFY_IRQ`).
    /// The first driver of a line gets the line directly; a second one makes it shared
    /// (`PciLine`, ADR-24).
    fn pci_irq(&mut self, index: usize, spi: u64) -> Result<(), SpawnError> {
        let line = (spi as usize)
            .checked_sub(self.pci_irq_base)
            .filter(|&i| i < 4)
            .ok_or(SpawnError::NoSuchProgram)?;
        let p = self.procs[index].as_ref().unwrap();
        let ntfn = p.ntfn.ok_or(SpawnError::NoSuchProgram)?;
        let (owner, cnode) = (owner_of(index), p.cnode);
        let (my_slot, my_badge) = (abi::CAP_IRQ, abi::NOTIFY_IRQ);
        let irq = self.pci_irqs[line].ok_or(SpawnError::NoSuchProgram)?;
        let init_ntfn = self.init_ntfn.ok_or(SpawnError::NoSuchProgram)?;
        let l = &mut self.pci_lines[line];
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
        let to_init = l.to_init;
        let cnode_of = |i: usize| self.procs[i].as_ref().map(|p| (p.cnode, abi::CAP_IRQ));
        let other_cnodes: Vec<(usize, (Slot, usize))> = others
            .iter()
            .filter_map(|&(j, i)| Some((j, cnode_of(i)?)))
            .collect();
        // A driver's IRQ cap on a shared line: its "acknowledge" signals init instead.
        let ack_cap = |(cnode, irq_cap): (Slot, usize), k: usize| -> Result<(), SpawnError> {
            let slot = slot_in(cnode, S, irq_cap);
            let _ = slot.delete();
            slot.mint(
                &abs(init_ntfn),
                CapRights::write_only(),
                abi::NOTIFY_BADGE | abi::NOTIFY_PCI_ACK0 << (8 * line + k),
            )
            .map_err(kernel)
        };
        let (send, new_to_init) = res::with(|r| -> Result<(Slot, Option<Slot>), SpawnError> {
            let send = r.alloc_copy(owner)?;
            abs(send)
                .mint(
                    &abs(ntfn),
                    CapRights::write_only(),
                    abi::NOTIFY_BADGE | my_badge,
                )
                .map_err(kernel)?;
            if !shared {
                cap::<sel4::cap_type::IrqHandler>(irq)
                    .irq_handler_set_notification(cap(send))
                    .map_err(kernel)?;
                let slot = slot_in(cnode, S, my_slot);
                let _ = slot.delete();
                slot.copy(&abs(irq), CapRights::all()).map_err(kernel)?;
                return Ok((send, None));
            }
            let mut new_to_init = None;
            if switching {
                let t = match to_init {
                    Some(t) => t,
                    None => {
                        let t = r.alloc_copy(ROOT)?;
                        abs(t)
                            .mint(
                                &abs(init_ntfn),
                                CapRights::write_only(),
                                abi::NOTIFY_BADGE | abi::NOTIFY_PCI_LINE0 << line,
                            )
                            .map_err(kernel)?;
                        new_to_init = Some(t);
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
            ack_cap((cnode, my_slot), k)?;
            Ok((send, new_to_init))
        })?;
        let l = &mut self.pci_lines[line];
        if new_to_init.is_some() {
            l.to_init = new_to_init;
        }
        l.holders[k] = Some((index, send));
        if switching {
            l.shared = true;
            l.pending = 0;
            // The first driver may have been about to acknowledge through the cap just replaced:
            // unmask now; a line still asserted fires again, into the shared path.
            let _ = cap::<sel4::cap_type::IrqHandler>(irq).irq_handler_ack();
        }
        if shared {
            log::info!(
                "pci: INTx line {spi} shared by {} drivers",
                others.len() + 1
            );
        }
        // Its devices may interrupt again (disabled when a previous driver ended), now that it
        // is there to clear them: earlier, a device still asserting the line would fire it
        // with no driver to answer.
        let bdfs = self.procs[index].as_ref().unwrap().pci.clone();
        for bdf in bdfs {
            self.pci_command(bdf, 0, INTX_DISABLE)?;
        }
        Ok(())
    }

    /// Driver `k` of shared line `line` is done (or gone): once all are, the line is
    /// acknowledged and can fire again.
    fn pci_done(&mut self, line: usize, k: usize) {
        let l = &mut self.pci_lines[line];
        if !l.shared || l.pending & (1 << k) == 0 {
            return;
        }
        l.pending &= !(1 << k);
        if l.pending != 0 {
            return;
        }
        let (now, hz) = (crate::counter(), crate::counter_hz());
        if now.saturating_sub(l.window) > hz / 100 {
            (l.window, l.count) = (now, 0);
        }
        l.count += 1;
        if l.count > STORM && self.devices.is_some() {
            if l.held_until.is_none() {
                log::warn!(
                    "pci: interrupt storm on line {}; slowed down",
                    self.pci_irq_base + line
                );
            }
            l.held_until = Some(now + hz / 1000);
            self.set_timer();
            return;
        }
        if let Some(irq) = self.pci_irqs[line] {
            let _ = cap::<sel4::cap_type::IrqHandler>(irq).irq_handler_ack();
        }
    }

    /// `DMA_ALLOC`: `len` bytes of physically contiguous memory mapped at `abi::DMA`; its
    /// address. 2 MiB: one large page. Less (headless builds): an untyped piece of the
    /// next power of two, retyped into small pages in order, so only that much is charged.
    fn dma_alloc(&mut self, index: usize, len: u64) -> Result<u64, SpawnError> {
        if len == 0 || len > abi::DMA_SIZE as u64 {
            return Err(SpawnError::TooManyArgs);
        }
        let p = self.procs[index].as_ref().unwrap();
        let (owner, vspace) = (owner_of(index), p.vspace);
        let len = (len as usize).next_multiple_of(PAGE);
        // ADR-51: a driver with a window: its data zone, mapped in dmaguard too.
        let side = self.guard_side(index);
        let note = |pa: u64, len: usize| {
            if let Some(g) = side {
                let w = &guard_table().windows[g.window];
                w.data_pa.store(pa, Ordering::Relaxed);
                w.data_len.store(len as u64, Ordering::Release);
            }
            pa
        };
        if len > LARGE / 2 {
            return res::with(|r| {
                let frame = r.alloc(owner, FrameObjectType::LargePage.blueprint())?;
                vspace::map(r, owner, cap(vspace), frame, abi::DMA, Rights::RW)?;
                if let Some(g) = side {
                    guard_map(r, owner, g, frame, abi::dmaguard::W_DATA, Rights::RW)?;
                }
                r.paddr(frame).ok_or(SpawnError::NoSuchProgram)
            })
            .map(|pa| note(pa, LARGE));
        }
        let bits = len.next_power_of_two().trailing_zeros() as usize;
        res::with(|r| -> Result<u64, SpawnError> {
            let ut = r.alloc(owner, ObjectBlueprint::Untyped { size_bits: bits })?;
            for k in 0..len / PAGE {
                let frame = r.alloc_copy(owner)?;
                cap::<sel4::cap_type::Untyped>(ut)
                    .untyped_retype(
                        &FrameObjectType::GRANULE.blueprint(),
                        &sel4::init_thread::slot::CNODE
                            .cap()
                            .absolute_cptr_for_self(),
                        frame as usize,
                        1,
                    )
                    .map_err(kernel)?;
                vspace::map(
                    r,
                    owner,
                    cap(vspace),
                    frame,
                    abi::DMA + k * PAGE,
                    Rights::RW,
                )?;
                if let Some(g) = side {
                    guard_map(
                        r,
                        owner,
                        g,
                        frame,
                        abi::dmaguard::W_DATA + k * PAGE,
                        Rights::RW,
                    )?;
                }
            }
            r.paddr(ut).ok_or(SpawnError::NoSuchProgram)
        })
        .map(|pa| note(pa, len))
    }

    /// `FRAMEBUFFER`: one untyped piece retyped into large pages, so the framebuffer is
    /// physically contiguous; charged to `ui`. The previous one is freed first.
    fn framebuffer(&mut self, index: usize, len: usize) -> Result<u64, SpawnError> {
        if len == 0 || len > abi::FRAMEBUFFER_MAX {
            return Err(SpawnError::TooManyArgs);
        }
        let p = self.procs[index].as_mut().unwrap();
        let (owner, vspace) = (owner_of(index), cap(p.vspace));
        let old = core::mem::take(&mut p.display);
        res::with(|r| old.iter().try_for_each(|&s| r.free(s))).expect("free framebuffer");
        let bits = len.next_power_of_two().max(LARGE).trailing_zeros() as usize;
        // No heap use inside res::with: room for the untyped and every page.
        let mut slots = Vec::with_capacity(1 + len.div_ceil(LARGE));
        let result = res::with(|r| -> Result<u64, SpawnError> {
            let ut = r.alloc(owner, ObjectBlueprint::Untyped { size_bits: bits })?;
            slots.push(ut);
            for k in 0..len.div_ceil(LARGE) {
                let frame = r.alloc_copy(owner)?;
                slots.push(frame);
                cap::<sel4::cap_type::Untyped>(ut)
                    .untyped_retype(
                        &FrameObjectType::LargePage.blueprint(),
                        &sel4::init_thread::slot::CNODE
                            .cap()
                            .absolute_cptr_for_self(),
                        frame as usize,
                        1,
                    )
                    .map_err(kernel)?;
                vspace::map(
                    r,
                    owner,
                    vspace,
                    frame,
                    abi::FRAMEBUFFER + k * LARGE,
                    Rights::RW,
                )?;
            }
            r.paddr(ut).ok_or(SpawnError::NoSuchProgram)
        });
        if result.is_err() {
            res::with(|r| slots.iter().rev().try_for_each(|&s| r.free(s))).expect("free");
            slots.clear();
        }
        self.procs[index].as_mut().unwrap().display = slots;
        // ADR-51: ui's data zone in dmaguard is its framebuffer (never mapped
        // there: dmaguard only checks that ramfb's record points into it).
        if let (Ok(pa), Some(w)) = (&result, self.procs[index].as_ref().unwrap().window) {
            let w = &guard_table().windows[w];
            w.data_pa.store(*pa, Ordering::Relaxed);
            w.data_len.store(len as u64, Ordering::Release);
        }
        result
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
                frames = frames_in_one_piece(r, owner, pages)?;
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

/// `net`'s arguments. Headless builds have the desktop's 52 TCP buffers too since with
/// 20, a program's half was 10 connections, too few for a web server.
fn net_args() -> Vec<&'static str> {
    alloc::vec!["net"]
}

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
    cnode_bits: usize,
    ep: Slot,
    ntfn: Option<Slot>,
    ready: Option<(Slot, Slot)>,
    replies: [Slot; abi::CAP_REPLY_COUNT],
    /// Its scheduling context (MCS, ADR-47).
    sc: Slot,
}

/// Slot `slot` of a process's CNode (`cnode` is its slot in init) of `2^bits` slots: programs
/// have `abi::CNODE_BITS`, servers `abi::SERVER_CNODE_BITS` (ADR-30).
fn slot_in(cnode: Slot, bits: usize, slot: usize) -> sel4::AbsoluteCPtr {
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
fn console(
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
}

/// Points the IRQ handler `irq` (kept by `init`) at the process's notification `ntfn` with
/// `NOTIFY_IRQ`, and gives the process a copy in `CAP_IRQ`.
fn bind_irq(
    r: &mut Allocator<Sel4>,
    owner: Owner,
    p: &Built,
    irq: Slot,
    ntfn: Slot,
) -> Result<(), SpawnError> {
    bind_irq_as(r, owner, p, irq, ntfn, abi::CAP_IRQ, abi::NOTIFY_IRQ)
}

/// `bind_irq`, with the handler at `slot` signalling `bit`.
fn bind_irq_as(
    r: &mut Allocator<Sel4>,
    owner: Owner,
    p: &Built,
    irq: Slot,
    ntfn: Slot,
    slot: usize,
    bit: u64,
) -> Result<(), SpawnError> {
    let irq_ntfn = r.alloc_copy(owner)?;
    abs(irq_ntfn)
        .mint(&abs(ntfn), CapRights::write_only(), abi::NOTIFY_BADGE | bit)
        .map_err(kernel)?;
    cap::<sel4::cap_type::IrqHandler>(irq)
        .irq_handler_set_notification(cap(irq_ntfn))
        .map_err(kernel)?;
    p.copy(slot, irq)
}

impl Built {
    fn slot(&self, slot: usize) -> sel4::AbsoluteCPtr {
        slot_in(self.cnode, self.cnode_bits, slot)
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
        let frame = map_new(r, client, client_vspace, client_at + off, Rights::RW, false)?;
        frames.push(frame);
        let copy = r.alloc_copy(client)?;
        abs(copy)
            .copy(&abs(frame), CapRights::all())
            .map_err(kernel)?;
        vspace::map(r, server, server_vspace, copy, server_at + off, Rights::RW)?;
    }
    Ok(frames)
}

/// Maps copies of `frames` (owned by someone else) into a process from `at` on.
/// Runs `f` with device frame `page` mapped in init (at `SCRATCH`; its address is passed).
fn on_device_page<R>(page: Slot, f: impl FnOnce(usize) -> R) -> Result<R, SpawnError> {
    res::with(|r| -> Result<R, SpawnError> {
        let copy = r.alloc_copy(ROOT)?;
        abs(copy)
            .copy(&abs(page), CapRights::all())
            .map_err(kernel)?;
        vspace::map(r, ROOT, VSPACE.cap(), copy, SCRATCH, Rights::Device)?;
        let out = f(SCRATCH);
        cap::<sel4::cap_type::UnspecifiedPage>(copy)
            .frame_unmap()
            .map_err(kernel)?;
        r.free(copy)?;
        Ok(out)
    })
}

/// The virtio-mmio network cards: QEMU `virt` describes 32 transports whether or not
/// a device sits behind them, so each one's registers are read (magic, device ID 1 = network).
/// A card keeps its registers' page and an IRQ handler (`handler`, made while init still holds
/// IRQControl); the other pages are freed.
fn find_mmio_nics(
    dtb: &fdt::Fdt,
    handler: impl Fn(usize) -> Result<Slot, SpawnError>,
) -> Result<Vec<NicCard>, SpawnError> {
    const MAGIC: u32 = 0x7472_6976; // "virt"
    let mut pages: Vec<(u64, Slot)> = Vec::new();
    let mut cards = Vec::new();
    for d in crate::dtb::all(dtb, "virtio,mmio") {
        let base = d.paddr & !(PAGE as u64 - 1);
        let page = match pages.iter().find(|p| p.0 == base) {
            Some(&(_, page)) => page,
            None => {
                let page = res::with(|r| {
                    r.alloc_device(ROOT, FrameObjectType::GRANULE.blueprint(), base)
                })?;
                pages.push((base, page));
                page
            }
        };
        let off = (d.paddr - base) as usize;
        // SAFETY: the page holds the transport; magic and device ID are 32-bit registers at
        // offsets 0 and 8.
        let read =
            |va: usize, at: usize| unsafe { ((va + off + at) as *const u32).read_volatile() };
        let (magic, id) = on_device_page(page, |va| (read(va, 0), read(va, 8)))?;
        if magic == MAGIC
            && id == 1
            && let Some(spi) = d.irq
        {
            log::info!(
                "virtio-mmio: network card at {:#x}, interrupt {spi}",
                d.paddr
            );
            cards.push(NicCard::Mmio {
                pa: d.paddr,
                page,
                irq: handler(spi)?,
            });
        }
    }
    let kept = |page: Slot| {
        cards
            .iter()
            .any(|c| matches!(c, NicCard::Mmio { page: p, .. } if *p == page))
    };
    for (_, page) in pages {
        if !kept(page) {
            res::with(|r| r.free(page))?;
        }
    }
    Ok(cards)
}

/// A page's checksum (the earlier victim page).
#[cfg(feature = "selftest")]
fn page_sum(va: usize) -> u64 {
    (0..PAGE / 8).fold(0u64, |h, k| {
        // SAFETY: the caller maps a page at `va`.
        let w = unsafe { ((va + 8 * k) as *const u64).read_volatile() };
        h.rotate_left(5) ^ w
    })
}

/// ADR-51: `init`'s table of driver windows, which `dmaguard` reads.
fn guard_table() -> &'static abi::dmaguard::Table {
    // SAFETY: mapped in `guard_pages` before any window is used; all atomics.
    unsafe { &*(INIT_GUARD_TABLE as *const abi::dmaguard::Table) }
}

fn guard_reports() -> &'static abi::dmaguard::Reports {
    // SAFETY: as `guard_table`.
    unsafe { &*(INIT_GUARD_REPORTS as *const abi::dmaguard::Reports) }
}

/// `dmaguard`'s side of a driver's window.
#[derive(Clone, Copy)]
struct GuardSide {
    ep: Slot,
    vspace: Slot,
    owner: Owner,
    window: usize,
}

/// Maps a copy of `src` (owned by the driver `owner`: it goes when the driver goes) at `at` in
/// `dmaguard`'s window `g.window`; page tables are `dmaguard`'s.
fn guard_map(
    r: &mut Allocator<Sel4>,
    owner: Owner,
    g: GuardSide,
    src: Slot,
    at: usize,
    rights: Rights,
) -> Result<(), SpawnError> {
    let copy = r.alloc_copy(owner)?;
    abs(copy)
        .copy(&abs(src), CapRights::all())
        .map_err(kernel)?;
    let va = abi::dmaguard::WINDOWS + g.window * abi::dmaguard::WINDOW + at;
    vspace::map(r, g.owner, cap(g.vspace), copy, va, rights)?;
    Ok(())
}

/// Opens window `g.window` for driver `p` while it is built: its `CAP_GUARD`, and its control
/// zone (read-write in `dmaguard`, read-only in the driver at `CONTROL`).
fn open_window(
    r: &mut Allocator<Sel4>,
    p: &Built,
    g: GuardSide,
    class: u64,
) -> Result<(), SpawnError> {
    use abi::dmaguard as d;
    let owner = owner_of(p.index);
    p.mint(d::CAP_GUARD, g.ep, ipc::badge(p.index as u64, 0))?;
    let ut = r.alloc(
        owner,
        ObjectBlueprint::Untyped {
            size_bits: d::control_size(class).trailing_zeros() as usize,
        },
    )?;
    for k in 0..d::control_size(class) / PAGE {
        let frame = r.alloc_copy(owner)?;
        cap::<sel4::cap_type::Untyped>(ut)
            .untyped_retype(
                &FrameObjectType::GRANULE.blueprint(),
                &sel4::init_thread::slot::CNODE
                    .cap()
                    .absolute_cptr_for_self(),
                frame as usize,
                1,
            )
            .map_err(kernel)?;
        vspace::map(r, owner, p.vspace, frame, d::CONTROL + k * PAGE, Rights::R)?;
        guard_map(r, owner, g, frame, d::W_CONTROL + k * PAGE, Rights::RW)?;
    }
    let w = &guard_table().windows[g.window];
    w.class.store(class, Ordering::Relaxed);
    w.control_pa.store(
        r.paddr(ut).ok_or(SpawnError::NoSuchProgram)?,
        Ordering::Relaxed,
    );
    w.control_len
        .store(d::control_size(class) as u64, Ordering::Relaxed);
    w.data_len.store(0, Ordering::Relaxed);
    w.config.store(0, Ordering::Relaxed);
    for b in 0..d::BARS {
        w.bar_len[b].store(0, Ordering::Relaxed);
    }
    w.generation.fetch_add(1, Ordering::Relaxed);
    w.client.store(p.index as u64 + 1, Ordering::Release);
    Ok(())
}

fn map_copies(
    r: &mut Allocator<Sel4>,
    owner: Owner,
    vspace: sel4::cap::VSpace,
    frames: &[Slot],
    at: usize,
) -> Result<(), SpawnError> {
    for (k, &frame) in frames.iter().enumerate() {
        let copy = r.alloc_copy(owner)?;
        abs(copy)
            .copy(&abs(frame), CapRights::all())
            .map_err(kernel)?;
        vspace::map(r, owner, vspace, copy, at + k * PAGE, Rights::RW)?;
    }
    Ok(())
}

/// Allocates a frame for a process and maps it, refusing to eat into the system reserve.
fn map_new(
    r: &mut Allocator<Sel4>,
    owner: Owner,
    vspace: sel4::cap::VSpace,
    vaddr: usize,
    rights: Rights,
    large: bool,
) -> Result<Slot, ResError> {
    let kind = if large {
        FrameObjectType::LargePage
    } else {
        FrameObjectType::GRANULE
    };
    let frame = r.alloc(owner, kind.blueprint())?;
    vspace::map(r, owner, vspace, frame, vaddr, rights).inspect_err(|_| {
        let _ = r.free(frame);
    })?;
    Ok(frame)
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
fn frames_in_one_piece(
    r: &mut Allocator<Sel4>,
    owner: Owner,
    pages: usize,
) -> Result<Vec<Slot>, ResError> {
    let bits = (pages * PAGE).next_power_of_two().trailing_zeros() as usize;
    let ut = r.alloc(owner, ObjectBlueprint::Untyped { size_bits: bits })?;
    let mut slots = Vec::with_capacity(pages + 1);
    slots.push(ut);
    let cnode = sel4::init_thread::slot::CNODE
        .cap()
        .absolute_cptr_for_self();
    let retype = |first: usize, n: usize| {
        cap::<sel4::cap_type::Untyped>(ut)
            .untyped_retype(&FrameObjectType::GRANULE.blueprint(), &cnode, first, n)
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
            frames_in_one_piece(r, owner, pages.len())?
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
