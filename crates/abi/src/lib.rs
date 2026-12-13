//! The contract between `init` and the programs it starts: process memory layout, the caps every
//! process gets, and the `control` codes of the system services. Requests themselves use the
//! handle protocol (`crates/ipc`). Documented in docs/architecture/process-layout.md and
//! docs/ipc/handle.md.
#![no_std]

pub const PAGE: usize = 4096;

/// The heap grows up from here, through `init`'s `GROW`.
pub const HEAP_BASE: usize = 0x10_0000_0000;
pub const HEAP_MAX: usize = 1 << 30;
/// Initial stack pointer. The stack is the `STACK_SIZE` bytes below; the page under it stays
/// unmapped as a guard. Stack, IPC buffer and arguments share one last-level page table.
pub const STACK_TOP: usize = 0x7f_0010_0000;
pub const STACK_SIZE: usize = 64 << 10;
pub const IPC_BUFFER: usize = 0x7f_0011_0000;
/// One read-only page of NUL-terminated strings; its length in bytes is passed in `x0`. Three
/// sections, separated by a string holding only `ARGS_SEPARATOR`: the arguments (the program
/// name first), the environment (`KEY=VALUE`), and the process settings (`cwd=/path`,
/// `stdin=console` or `stdin=fs:<token>`, the same for `stdout` and `stderr`). Missing sections
/// mean: no environment, `/`, the console (docs/architecture/process-layout.md).
pub const ARGS: usize = 0x7f_0012_0000;
pub const ARGS_SEPARATOR: u8 = 0x1e;
/// A program's temporary buffer for the image of a program it starts (`init::EXEC_BUFFER`).
pub const EXEC: usize = 0x58_0000_0000;
pub const EXEC_MAX: usize = 4 << 20;
/// a buffer over 1 MiB (`/bin/wasm`) comes in 2 MiB pages, a few instead of
/// hundreds; here, apart from `EXEC`, whose page table smaller buffers leave behind.
pub const EXEC_LARGE: usize = EXEC + EXEC_MAX;

/// Where `init` maps an `EXEC` buffer of `len` bytes.
pub const fn exec_at(len: usize) -> usize {
    if len > 1 << 20 { EXEC_LARGE } else { EXEC }
}
/// A program's scratch memory (`init::SCRATCH`): fresh pages it hands back whole when done, so
/// a long-running program does not keep memory it needed only for a moment (Argon2's 8 MiB in
/// `login` and `sshd`). 2 MiB-aligned: large pages.
pub const SCRATCH: usize = 0x5a_0000_0000;
pub const SCRATCH_MAX: usize = 16 << 20;

/// ADR-42: a program's code region (`init::CODE`): read-write until
/// `init::CODE_SEAL` finds a trusted signature on it, then read-only and executable for good.
pub const CODE: usize = 0x5e_0000_0000;
pub const CODE_MAX: usize = 64 << 20;

/// Shared memory of a process's sessions, on the client side (ADR-9): `read`/`write` name an
/// offset and length in these regions. All three share one 2 MiB page table.
pub const SHM_INIT: usize = 0x20_0000_0000;
pub const SHM_INIT_SIZE: usize = PAGE;
pub const SHM_UI: usize = 0x20_0001_0000;
pub const SHM_UI_SIZE: usize = 16 << 10;
/// Session with the server given to `spawn(.., connect)`.
pub const SHM_CONNECT: usize = 0x20_0002_0000;
pub const SHM_CONNECT_SIZE: usize = 64 << 10;
/// Session with `fs` (file data).
pub const SHM_FS: usize = 0x20_0003_0000;
pub const SHM_FS_SIZE: usize = 64 << 10;
/// Session with `net` (socket data). Small: every process has one, and a process
/// must cost at most 256 KiB; socket data moves 8 KiB per call.
pub const SHM_NET: usize = 0x20_0004_0000;
pub const SHM_NET_SIZE: usize = 8 << 10;
/// Session with `usb` (ADR-49), made by `init::USB_CONNECT`: one transfer's data
/// (`usb::TRANSFER_MAX`).
pub const SHM_USB: usize = 0x20_0005_0000;
pub const SHM_USB_SIZE: usize = 64 << 10;
/// Server side: the session region of client `i` (its process index, from the badge) is at
/// `SESSIONS + i * SESSION_STRIDE`.
pub const SESSIONS: usize = 0x30_0000_0000;
pub const SESSION_STRIDE: usize = 64 << 10;

/// Every process gets a CNode of `2^CNODE_BITS` slots.
pub const CNODE_BITS: usize = 6;
/// Handle to `init` (process services), badged with the process index.
pub const CAP_INIT: usize = 1;
// Slot 2 was the fault endpoint; with MCS the TCB holds it (ADR-47).
pub const CAP_STDIN: usize = 3;
pub const CAP_STDOUT: usize = 4;
pub const CAP_STDERR: usize = 5;
/// Handle to `devices` (time).
pub const CAP_DEVICES: usize = 6;
/// The process's own endpoint: clients connected to it send here (every process can serve).
pub const CAP_SERVE: usize = 7;
/// Handle to the server given to `spawn(.., connect)`.
pub const CAP_CONNECT: usize = 8;
/// Handle to `fs` (files).
pub const CAP_FS: usize = 9;
/// Handle to `net` (sockets).
pub const CAP_NET: usize = 10;
/// The program's surface on `ui`, once `ui::SURFACE` made one.
pub const CAP_SURFACE: usize = 11;
/// Programs: their "ready" notification (ADR-30), which servers signal when a handle
/// armed with `poll::ARM` is ready and `devices` at a `READY_AT` deadline (`libos::poll`).
pub const CAP_READY: usize = 12;
/// Handle to `usb` (USB pipes), once `init::USB_CONNECT` gave one (root only).
pub const CAP_USB: usize = 13;
/// Servers: send caps to each program's ready notification, at `READY_FIRST + client index`,
/// badged with the server's `poll::FROM_*` bit. Servers have `SERVER_CNODE_BITS` CNodes.
pub const READY_FIRST: usize = 256;
pub const SERVER_CNODE_BITS: usize = 9;

/// Waiting for several handles at once (ADR-30).
pub mod poll {
    /// `control` code on a handle of `net`, `fs` or `ui` (stdin): `offset` = the events wanted;
    /// `len` = the handle where the server names handles in `len` (`net`, `fs`). Reply: the
    /// events ready now; if none, the server signals the caller's `CAP_READY` once when one is.
    pub const ARM: u64 = 32;
    /// Events.
    pub const READ: u64 = 1;
    pub const WRITE: u64 = 2;
    /// The other end closed, or the handle failed: a read returns at once.
    pub const HUP: u64 = 4;
    /// Badge bits of the signals, by who sent them.
    pub const FROM_UI: u64 = 1;
    pub const FROM_DEVICES: u64 = 2;
    pub const FROM_FS: u64 = 4;
    pub const FROM_NET: u64 = 8;
    /// ADR-50: `usb`, a USB transfer ended.
    pub const FROM_USB: u64 = 16;
    /// `init`: a server started again; arm everything again.
    pub const FROM_INIT: u64 = 128;
}
/// ADR-58: drivers and `dmaguard` only: their own VSpace, for the cache operations
/// around DMA (`libos::dma`). Without frame or page table caps it maps nothing.
pub const CAP_VSPACE_SELF: usize = 31;
/// Server extras: the IRQ handler, `IRQControl` (for `devices`' timer), and a send cap to the
/// process's bound notification (for registering wake-ups).
pub const CAP_IRQ: usize = 16;
pub const CAP_IRQ_CONTROL: usize = 17;
pub const CAP_NOTIFICATION: usize = 18;
/// `devices` only (ADR-47): its timer thread's TCB and scheduling context, the
/// `SchedControl` cap to configure that, and the notification the thread waits on to be armed.
pub const CAP_TIMER_TCB: usize = 19;
pub const CAP_TIMER_SC: usize = 26;
pub const CAP_SCHED_CONTROL: usize = 27;
pub const CAP_TIMER_ARM: usize = 28;
/// `devices` only: seL4's SMC cap, for PSCI power off and reset.
pub const CAP_SMC: usize = 20;
/// `devices` only (ADR-61): its software watchdog thread, which `init` made with a
/// 1 s period at the top priority and its own IPC buffer at `WATCHDOG_IPC`.
pub const CAP_WATCHDOG_TCB: usize = 70;
pub const WATCHDOG_IPC: usize = 0x7f_0013_0000;
/// `devices` only: a send cap to `fs`'s notification (`NOTIFY_TIMER`), for `devices::ALARM`.
pub const CAP_ALARM: usize = 21;
/// Servers' reply objects (MCS, ADR-47): each request binds its caller to one; a deferred
/// reply keeps it bound until answered. `init` keeps the originals.
pub const CAP_REPLY_FIRST: usize = 32;
pub const CAP_REPLY_COUNT: usize = 32;

/// Badge bit of a thread's fault endpoint: tells `init` a message is a fault, not a request.
pub const FAULT_BADGE: u64 = 1 << 62;
/// Badge bit of signals on a server's bound notification; never set on endpoint badges.
pub const NOTIFY_BADGE: u64 = 1 << 63;
pub const NOTIFY_IRQ: u64 = 1;
pub const NOTIFY_LOG: u64 = 2;
pub const NOTIFY_TIMER: u64 = 4;
/// `fs` only: some clients ended (bits in `FsPage::ended`); their handles are closed.
pub const NOTIFY_CLIENTS: u64 = 8;
/// `fs` only: the power button was pressed: sync, then `devices::SHUTDOWN`.
pub const NOTIFY_POWER: u64 = 16;
/// `devices` only: `init` set a new `DevPage::init_deadline`.
pub const NOTIFY_INIT_TIMER: u64 = 32;
/// `devices` only: the PL031's alarm, its timer's backup (`CAP_RTC_IRQ`).
pub const NOTIFY_RTC: u64 = 128;
/// `devices` only: the PL031's interrupt handler, when the DTB names its line.
pub const CAP_RTC_IRQ: usize = 29;
/// ADR-54, drivers and servers: a handle to `sysinit` (`MAP_PCI`, `PCI_IRQ`,
/// `DMA_ALLOC`, `FRAMEBUFFER`, `DEVICES_READY`, `POWER_BUTTON` go there).
pub const CAP_SYSINIT: usize = 30;
/// A send cap to `init`'s own notification (`devices` only), signalled at `init_deadline`.
pub const CAP_INIT_ALARM: usize = 22;
/// `devices` only: a send cap to `net`'s notification (`NOTIFY_TIMER`), for `ALARM` with
/// `len` = 1.
pub const CAP_NET_ALARM: usize = 23;
/// `devices` only: a send cap to `usb`'s notification (`NOTIFY_TIMER`), for `ALARM`
/// with `len` = 3.
pub const CAP_USB_ALARM: usize = 24;
/// `devices` only: a send cap to `ui`'s notification (`NOTIFY_TIMER`), for `ALARM` with `len` = 2.
pub const CAP_UI_ALARM: usize = 25;
/// `ui` only: `usb` put input events in the `HidPage`.
pub const NOTIFY_USB: u64 = 64;
/// Test builds (38.0): a driver (`nic`, `blk`, `usb`) is told to have its device
/// reach the address in its shared page, outside its zone (`init::DMA_TEST`).
pub const NOTIFY_ATTACK: u64 = 512;

/// ADR-54: `sysinit`, the process that starts the system servers and drivers and
/// holds their devices, DMA regions and `dmaguard` windows, for `init`.
pub mod sysinit {
    /// Its CNode: a root task's shape (a slot's CPtr is its index, resolved to 64 bits).
    pub const CNODE_BITS: usize = 13;
    /// Its own CNode and VSpace.
    pub const CAP_CNODE: usize = 64;
    pub const CAP_VSPACE: usize = 65;
    /// Its own endpoint, unbadged: it mints drivers' `CAP_SYSINIT` from it.
    pub const CAP_SELF_EP: usize = 67;
    /// `init`'s pages it reads or maps into servers: the `HidPage` (`ui`, `usb`) and the
    /// `DevPage` (the cards `devices` found).
    pub const CAP_HID_PAGE: usize = 68;
    pub const CAP_DEV_PAGE: usize = 69;
    /// The caps of server `index` (`SERVER_NEW`): `child(index) + CHILD_*`.
    pub const CHILD: usize = 1024;
    pub const CHILD_STRIDE: usize = 8;
    pub const CHILD_CNODE: usize = 0;
    pub const CHILD_VSPACE: usize = 1;
    pub const CHILD_EP: usize = 3;
    pub const CHILD_NTFN: usize = 4;
    pub const fn child(index: usize) -> usize {
        CHILD + index * CHILD_STRIDE
    }
    /// The owner `OBJ_*` names for `sysinit` itself.
    pub const SELF: u64 = 0xffff;
    /// Slots from here on are `sysinit`'s to use.
    pub const FREE_FIRST: usize = CHILD + 256 * CHILD_STRIDE;
    /// The page `init` shares with it (`SysPage`).
    pub const PAGE_AT: usize = 0x40_000c_0000;
    /// A copy of the device tree (its length in the `dtb=` argument), read-only.
    pub const DTB_AT: usize = 0x40_0100_0000;
    pub const DTB_MAX: usize = 64 << 10;
    /// Its notification bit: `SysPage` has new events.
    pub const NOTIFY_EVENTS: u64 = 1 << 56;

    /// Server kinds (`init::SERVER_NEW`).
    pub const KIND_UI: u64 = 1;
    pub const KIND_DEVICES: u64 = 2;
    pub const KIND_FS: u64 = 3;
    pub const KIND_NET: u64 = 4;
    pub const KIND_NIC: u64 = 5;
    pub const KIND_BLK: u64 = 6;
    pub const KIND_USB: u64 = 7;
    pub const KIND_DMAGUARD: u64 = 8;

    /// Frame kinds (`init::OBJ_NEW`): `obj(kind, owner index)`.
    pub const OBJ_FRAME: u64 = 1;
    pub const OBJ_LARGE_PAGE: u64 = 2;
    pub const fn obj(kind: u64, owner: u64) -> u64 {
        kind << 16 | owner
    }

    /// Events from `init` (`SysPage::events`).
    pub const EVENT_ENDED: u32 = 1;
    /// `which` (`init`'s service order) must start (again).
    pub const EVENT_START: u32 = 2;
    /// `/sbin/net`'s image came from `fs`: `net` can start.
    pub const EVENT_NET_IMAGE: u32 = 3;
    /// Test builds (`init::DMA_TEST`, `DMA_CHECK`): the "bad driver" (`index`: 0 nic0, 1 blk,
    /// 2 usb), and whether the page it aimed at is unchanged (`SysPage::dma`).
    pub const EVENT_DMA_TEST: u32 = 4;
    pub const EVENT_DMA_CHECK: u32 = 5;
    /// `SysPage::dma`: asked, page unchanged, page changed (or no such driver).
    pub const DMA_PENDING: u32 = 1;
    pub const DMA_UNCHANGED: u32 = 2;
    pub const DMA_FAILED: u32 = 3;
    pub const EVENTS: usize = 32;
}

/// One event of `SysPage` (`sysinit::EVENT_*`).
#[repr(C)]
pub struct SysEvent {
    pub kind: core::sync::atomic::AtomicU32,
    /// A process index, or a service's position in `init`'s table.
    pub index: core::sync::atomic::AtomicU32,
    pub code: core::sync::atomic::AtomicI64,
}

/// The page `init` and `sysinit` share (ADR-54): a ring of events `init` writes
/// (`head`) and `sysinit` takes (`tail`).
#[repr(C)]
pub struct SysPage {
    pub head: core::sync::atomic::AtomicU32,
    pub tail: core::sync::atomic::AtomicU32,
    pub events: [SysEvent; sysinit::EVENTS],
    /// Test builds: `dmatest`'s result (`sysinit::DMA_*`).
    pub dma: core::sync::atomic::AtomicU32,
}
/// `init`'s own notification: PCIe INTx line `i` fired while several drivers share it
///; `init` signals each of them.
pub const NOTIFY_PCI_LINE0: u64 = 1 << 8;
/// `init`'s own notification: driver `k` of shared line `line` is done with an interrupt
/// (`NOTIFY_PCI_ACK0 << (8 * line + k)`, k < 8); its `CAP_IRQ` signals this (ADR-24).
pub const NOTIFY_PCI_ACK0: u64 = 1 << 16;

/// Page shared by `init` and `devices`: `init`'s wake-up time (the service
/// manager's restart backoff; ticks of `CNTVCT`, `u64::MAX` = none).
/// the wall clock as last set (µs since the epoch at counter 0; 0 = not set, use the
/// RTC) and its source, which outlive a restart of `devices`.
#[repr(C)]
pub struct DevPage {
    pub init_deadline: core::sync::atomic::AtomicU64,
    pub wall_base_us: core::sync::atomic::AtomicU64,
    pub clock_source: core::sync::atomic::AtomicU64,
    /// the network cards (virtio-net; Intel 82574L, 82576) `devices` found on PCI bus 0, as `bdf + 1` (0: none),
    /// written before `DEVICES_READY`. `init` starts a `nic` for each.
    pub nics: [core::sync::atomic::AtomicU32; nic::MAX],
    /// earlier, a black box for hangs: per process slot (`init`'s index), the first 8 bytes
    /// of its name, its pid and the physical address of its TCB object (0: none). `init` logs
    /// where this lies at boot; on a silent console `xtask` reads it, and the TCBs (the
    /// kernel's saved registers and thread state), through QEMU's monitor.
    pub black_box: [[core::sync::atomic::AtomicU64; 3]; BLACK_BOX_SLOTS],
    /// The last processes that ended, oldest overwritten: name's first 8 bytes, pid, exit code
    /// (`ended_next` counts them all).
    pub ended: [[core::sync::atomic::AtomicU64; 3]; 16],
    pub ended_next: core::sync::atomic::AtomicU64,
}

/// Processes the black box covers (`DevPage::black_box`).
pub const BLACK_BOX_SLOTS: usize = 64;

/// Where `devices` maps its `DevPage`.
pub const DEV_PAGE: usize = 0x40_0004_0000;

/// The start of the session page of `init::SPAWN`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SpawnHeader {
    /// Length of the strings that follow.
    pub strings: u32,
    /// 1: the new process gets the console's input (it becomes the foreground).
    pub focus: u32,
    /// The new process's user and group ids; `u32::MAX`: the caller's. Only a root process
    /// may give another (`login`, `sudo`).
    pub uid: u32,
    pub gid: u32,
    /// Its terminal on `ui` (a Terminal window's, from `ui::TTY_OPEN`); `u32::MAX`:
    /// the caller's. `ui` lets only the terminal's user (or root) use it.
    pub tty: u32,
    /// 1: the user's desktop session, the one program allowed `ui::DESKTOP`. Only a
    /// root process (`login`) may ask for it.
    pub session: u32,
    /// 1: a daemon (`svcd`): it may take the daemons' share of memory and of the
    /// servers' tables (ADR-39). Only a root process may ask for it.
    pub daemon: u32,
    /// 1: the program replaces the caller, as Unix's `exec`. It takes the caller's
    /// PID, parent, children, terminal, console, user and daemon mark; the caller ends without an
    /// exit code of its own once the new program has its standard streams (`init::EXEC_DONE`),
    /// and `SPAWN` does not reply to it. Not for servers or the shell `init` restarts.
    pub exec: u32,
}

/// Terminals `ui` keeps: 0 is the console (serial port, the screen's text console), the others
/// are Terminal windows.
pub const TTYS: usize = 16;

/// `init::GETUID`'s reply: uid | gid << 16 | real uid << 32 (the real uid differs from the uid
/// in a privileged program started by another user, such as `sudo`).
pub const fn ids(uid: u32, gid: u32, real_uid: u32) -> u64 {
    (uid as u64 & 0xffff) | (gid as u64 & 0xffff) << 16 | (real_uid as u64 & 0xffff) << 32
}

/// `control` codes of `init` (the `handle` word of the request).
pub mod init {
    /// Starts a program from the image in the caller's `EXEC` buffer (`offset` = image length),
    /// which this frees. Session page: `SpawnHeader`, then the strings of the new process's
    /// `ARGS` page, NUL-separated. Reply: the PID.
    pub const SPAWN: u64 = 1;
    /// `offset` = PID. Reply when it ends: its exit code, or `KILLED` after a fault.
    /// `offset` = `ANY_CHILD` (`svcd`): reply when any child of the caller has ended:
    /// its PID (a `WAIT` for that PID then gives its code at once); `NotFound` if it has none.
    /// With `ANY_CHILD`, `len` > 0 is a timeout in µs: `TimedOut` when no child ended by then
    /// (`svcmgr`'s backoff).
    pub const WAIT: u64 = 2;
    pub const ANY_CHILD: u64 = u64::MAX;
    /// `offset` = PID.
    pub const KILL: u64 = 3;
    /// `offset` = exit code. No reply.
    pub const EXIT: u64 = 4;
    /// `offset` = bytes. Reply: start of the new heap memory.
    pub const GROW: u64 = 5;
    pub const GETPID: u64 = 6;
    /// Process table into the session page as `ProcInfo` records. Reply: the number of records.
    pub const PS: u64 = 7;
    /// `MemInfo` into the session page.
    pub const MEMINFO: u64 = 8;
    /// `offset` = bytes (at most `EXEC_MAX`): fresh memory mapped at `EXEC` in the caller, for
    /// the image of the next `SPAWN`. Replaces a previous buffer.
    pub const EXEC_BUFFER: u64 = 9;
    /// `offset` = bytes (at most `SCRATCH_MAX`; 0: none): fresh zeroed memory at `SCRATCH` in
    /// the caller, replacing the previous scratch memory, which goes back to the pool.
    pub const SCRATCH: u64 = 26;
    /// `offset` = how many steps below its priority the caller runs from now on (    /// `/bin/wasm` runs modules below the other programs and `sshd`). Only down: never above
    /// the priority it was started with.
    pub const NICE: u64 = 27;
    /// `offset` = new end of the caller's heap (on a 2 MiB boundary, past its first 2 MiB):
    /// the memory above it goes back to the pool (ADR-39).
    pub const SHRINK: u64 = 28;
    /// ADR-42. `offset` = bytes (at most `CODE_MAX`; 0: none): fresh zeroed,
    /// read-write memory at `CODE` in the caller, replacing its code region.
    pub const CODE: u64 = 29;
    /// The caller's code region holds an `.aot` file (`crates/aotfile`): `init` checks its
    /// signature against the trusted keys and maps the region read-only and executable. Bad:
    /// `NotPermitted` (key, signature) or `BadRequest` (format), and the region stays
    /// read-write, never executable. Reply: the compiled module's length.
    pub const CODE_SEAL: u64 = 30;
    /// From `fs` only: `/etc/aot-keys` (`len` bytes) in its session page.
    pub const AOT_KEYS: u64 = 31;
    /// a program started by `exec` (`SpawnHeader::exec`) took its standard streams
    /// (redeemed their tokens): the program it replaces can go. libos sends it before `main`.
    pub const EXEC_DONE: u64 = 32;
    /// ADR-46, `svcmgr` only: its decision on a system service, `offset` = its index
    /// in `SVC_LIST`'s order, `len` = `SVC_START` (now), `SVC_LATER` (it will start it after a
    /// delay) or `SVC_STOPPED` (not again). `init` reports them in `SVC_LIST`.
    pub const SVC_SET: u64 = 33;
    pub const SVC_START: u64 = 0;
    pub const SVC_LATER: u64 = 1;
    pub const SVC_STOPPED: u64 = 2;
    /// `fs` only: `/sbin/svcmgr`'s image in its `EXEC` buffer (`offset` = length), as for
    /// `LEADER_IMAGE`; `init` starts the service manager from it.
    pub const SVCMGR_IMAGE: u64 = 34;
    /// ADR-47: a program that serves requests (`crates/server`) gets
    /// `CAP_REPLY_COUNT` reply objects at `CAP_REPLY_*`, from its own memory; services have
    /// theirs from the start. Asking again does nothing.
    pub const REPLIES: u64 = 35;
    /// ADR-49, root only: a handle to `usb` at `CAP_USB` and a session at
    /// `SHM_USB`, kept when `usb` starts again. Asking again does nothing.
    pub const USB_CONNECT: u64 = 36;
    /// ADR-50, from `ui`, `fs`, `net`, `usb` before their first wait: `init` binds
    /// the server's scheduling context to its notification as well. When the server waits on
    /// its endpoint the kernel takes the context off the thread (`maybeReturnSchedContext`):
    /// requests then run on their callers' (MCS's fastpath), its signals on its own.
    pub const PASSIVE: u64 = 37;
    /// ADR-51, test builds, root: the "bad driver". `init` makes a page of its
    /// own (a pattern), then has a driver ask its device, through `dmaguard`, to reach it:
    /// `offset` 0 `nic0` (`NicPage::attack`), 1 `blk` (`BlkPage::attack`), 2 `usb`
    /// (`HidPage::attack`); `NOTIFY_ATTACK`. Reply: 0 asked; then `DMA_CHECK`: 1 if the page is
    /// as it was (and frees it).
    pub const DMA_TEST: u64 = 38;
    /// ADR-54, from `sysinit` only: a new system server of kind `offset & 0xff`
    /// (`sysinit::KIND_*`; a card's index in `offset >> 8 & 0xff`), its arguments in the session
    /// page (`len` bytes, NUL-separated). `init` builds it from the image it holds, with its
    /// endpoint, bound notification, scheduling context and reply objects, and links what `init`
    /// itself shares with that kind; it waits until `SERVER_RUN`. Its caps go to `sysinit`'s
    /// slots `sysinit::child(index)`. Reply: its process index.
    pub const SERVER_NEW: u64 = 40;
    /// From `sysinit` only: server `offset` (from `SERVER_NEW`) is ready; `init` starts it.
    pub const SERVER_RUN: u64 = 41;
    /// From `sysinit` only: a new object `sysinit::obj(..)` in `offset`, charged to process
    /// index `offset & 0xffff` (`sysinit` itself or a server it made), a copy put at `sysinit`'s
    /// slot `len`. Reply: its physical address (0 if none) in bits 0-47, `init`'s handle for
    /// `OBJ_FREE` in bits 48-63.
    pub const OBJ_NEW: u64 = 42;
    /// From `sysinit` only: the device frame at physical address `offset` (page aligned),
    /// charged to process index `len >> 32`, at `sysinit`'s slot `len & 0xffff_ffff`. Reply:
    /// as `OBJ_NEW`'s.
    pub const OBJ_DEVICE: u64 = 43;
    /// From `sysinit` only: the IRQ handler of GIC interrupt `offset` (made once; `init` keeps
    /// it) copied to `sysinit`'s slot `len`.
    pub const OBJ_IRQ: u64 = 44;
    /// From `sysinit` only: `len >> 32 & 0xffff` frames (large pages if bit 63) of one
    /// physically contiguous piece, charged to process index `offset`, at `sysinit`'s slots from
    /// `len & 0xffff_ffff` on. Reply: the piece's physical address.
    pub const OBJ_PIECE: u64 = 45;
    /// From `sysinit` only: frees object `offset`, one `OBJ_NEW` or `OBJ_PIECE` charged to
    /// `sysinit` itself (its handle: bits 48 and up of that reply).
    pub const OBJ_FREE: u64 = 47;
    /// From `sysinit` only (it has no console): a line of `offset` bytes in its session page
    /// for the system log.
    pub const LOG: u64 = 48;
    /// From `sysinit` only: a page table for process `offset`'s VSpace (`sysinit` itself or a
    /// server it made), charged to it, mapped where address `len` needs one.
    pub const OBJ_PT: u64 = 49;
    /// From `sysinit` only: server `offset` (from `SERVER_NEW`, not yet running) could not be
    /// filled in; `init` frees it, which is not a crash (nothing restarts it).
    /// Test builds (`wdtest`, root): `init` hangs for good, so that the watchdog
    /// must reset the machine.
    pub const HANG: u64 = 51;
    pub const SERVER_DROP: u64 = 50;
    pub const DMA_CHECK: u64 = 39;
    /// Reply: `abi::ids(uid, gid, real uid)` of the caller.
    pub const GETUID: u64 = 16;
    /// The system services as `ServiceInfo` records in the session page; reply: how many.
    pub const SVC_LIST: u64 = 17;
    /// Root only: `offset` = a service's index in `SVC_LIST`: ends it and starts it again.
    pub const SVC_RESTART: u64 = 18;
    /// From `fs` only: the text of `/etc/services` (`len` bytes) in its session page.
    pub const SERVICES: u64 = 19;
    /// From `fs` only: the image in its `EXEC` buffer is `/bin/login`, the console's leader
    /// (the shell before). `init` checks it is the login built with this system (its
    /// SHA-256), keeps a copy and starts it, again whenever it ends.
    pub const LEADER_IMAGE: u64 = 15;
    /// From `fs` only: the image in its `EXEC` buffer is `/sbin/net`, checked like `login`'s;
    /// `init` starts the `net` service from it unless it runs. `fs` sends it after
    /// mounting and whenever `FsPage::want_net` is set.
    pub const NET_IMAGE: u64 = 20;
    /// From `devices` only, once it has started (and printed what it prints at start):
    /// `init` gives `ui` a handle to `devices` (USB moved to `usb`).
    pub const DEVICES_READY: u64 = 21;
    /// Servers only: maps BAR `offset >> 8` of PCI function `offset & 0xff` (bus 0) into the
    /// caller at the next free place of its `MMIO` window. Reply: the address. BAR 6 means the
    /// function's 4 KiB configuration page (virtio finds its structures there).
    pub const MAP_PCI: u64 = 11;
    pub const PCI_CONFIG_BAR: u8 = 6;
    /// Servers only: the IRQ handler for GIC interrupt `offset` (a PCIe INTx line) into
    /// `CAP_IRQ`, signalling the caller's notification with `NOTIFY_IRQ`. Several drivers may
    /// share a line: each services its device, then acknowledges `CAP_IRQ`, which
    /// on a shared line tells `init` (it acknowledges the line once every driver did).
    pub const PCI_IRQ: u64 = 12;
    /// Servers only: `offset` bytes (at most `DMA_SIZE`) of physically contiguous RAM mapped at
    /// `DMA`. Reply: the physical address.
    pub const DMA_ALLOC: u64 = 13;
    /// From `devices` when the power button is pressed, or `ui` when the desktop's menu asks to
    /// power off: `init` signals `fs` (`NOTIFY_POWER`), which writes the disk cache back and
    /// powers off. An error reply: no `fs`, power off now.
    pub const POWER_BUTTON: u64 = 14;
    /// From `ui` only: Ctrl+C was typed on terminal `offset`; ends its foreground program
    /// (never the console's shell).
    pub const INTERRUPT: u64 = 10;
    /// From `ui` only: the window of process `offset` has the focus: it runs at the
    /// focus priority, the previous one goes back (ADR-14).
    pub const FOCUS: u64 = 24;
    /// From `ui` only: ends program `offset` (the user chose to force quit a
    /// window that did not close).
    pub const END: u64 = 25;
    /// From `ui` only: `offset` bytes (at most `FRAMEBUFFER_MAX`) of physically
    /// contiguous RAM mapped at `FRAMEBUFFER`, replacing the previous one. Reply: the physical
    /// address.
    pub const FRAMEBUFFER: u64 = 22;
    /// From `ui` only: `len` bytes (at most `SURFACE_MAX`, 0 = none) of fresh RAM
    /// charged to process `offset`, mapped at `SURFACE` in it and at
    /// `SURFACES + offset * SURFACE_MAX` in `ui`, replacing its previous surface memory.
    pub const SURFACE: u64 = 23;
    /// Exit code reported for a process killed after a fault.
    pub const KILLED: i64 = i64::MIN;
}

/// `control` codes of `devices`.
pub mod devices {
    /// `offset` = microseconds. Reply when they have passed.
    pub const SLEEP: u64 = 1;
    /// Reply: seconds since the Unix epoch.
    pub const WALL_CLOCK: u64 = 2;
    /// Powers the machine off (PSCI SYSTEM_OFF). No reply.
    pub const SHUTDOWN: u64 = 3;
    /// Resets the machine (PSCI SYSTEM_RESET). No reply.
    pub const REBOOT: u64 = 4;
    /// `offset` = microseconds: then `fs` is signalled (`NOTIFY_TIMER` through `CAP_ALARM`), or
    /// `net` if `len` = 1 (`CAP_NET_ALARM`), `ui` if `len` = 2 (`CAP_UI_ALARM`), `usb` if `len` =
    /// 3 (`CAP_USB_ALARM`). Replies at once; `fs` uses it to write cached data
    /// back within a second, `net` for TCP/IP timers. System processes only.
    pub const ALARM: u64 = 7;
    /// Reply: 8 random bytes (salts, tokens).
    pub const RANDOM: u64 = 8;
    /// `offset` = 8 bytes of entropy to mix in (`fs` sends the seed it keeps on the disk).
    pub const ADD_ENTROPY: u64 = 9;
    /// `offset` = microseconds since the Unix epoch, `len` = its source (`clock::*`): sets the
    /// wall clock. `net` (SNTP) and root only.
    pub const SET_WALL_CLOCK: u64 = 10;
    /// Reply: where the wall clock was last set from (`clock::*`).
    pub const CLOCK_SOURCE: u64 = 11;
    /// `offset` = a correction in µs (an `i64`), applied gradually at 0.5 ms a second (earlier,
    /// SNTP's slew); a later `SET_WALL_CLOCK` cancels what is left. `net` and root only.
    pub const ADJUST_WALL_CLOCK: u64 = 13;
    /// Reply: µs since the Unix epoch (SNTP measures its offset with it).
    pub const WALL_CLOCK_US: u64 = 14;
    /// `offset` = microseconds from now (0: cancel): then the caller's `CAP_READY` is signalled
    /// (`poll::FROM_DEVICES`). One per program; a new one replaces the old (ADR-30).
    pub const READY_AT: u64 = 12;
    /// Reply: how late `devices`' timer has been at most (chaos): ms its thread woke
    /// after its target in the high 32 bits, ms a sleeper was woken after its deadline in the
    /// low 32.
    pub const TIMER_LATE: u64 = 15;
    /// Reply: how often the PL031's alarm found the timer more than a second late and woke it
    /// (low 32 bits), and how often the timer thread, woken before its target, yielded another
    /// period (high 32).
    /// ADR-60: `svcmgr` is alive and `init` answered it: the watchdogs are fed
    /// (system processes and root only); ADR-61: the software one on every machine.
    /// `offset` 1, test builds: the software watchdog stops (`wdtest hw`). `offset` 2: 1 if it
    /// was fed since `devices` started (`wdtest` waits for it: on an SD card `svcmgr` starts
    /// after the login prompt).
    pub const WATCHDOG: u64 = 17;
    pub const TIMER_RESCUES: u64 = 16;
    /// Sources of the wall clock.
    pub mod clock {
        /// The PL031 real-time clock, read at boot.
        pub const RTC: u64 = 0;
        /// SNTP, by `net`.
        pub const NTP: u64 = 1;
        /// Set by hand (`date -s`).
        pub const MANUAL: u64 = 2;
    }
    /// Reply: number of PCI functions found on bus 0.
    pub const PCI_COUNT: u64 = 5;
    /// `offset` = index * `pci::FIELDS` + field. Reply: that field of PCI function `index`.
    pub const PCI_INFO: u64 = 6;
}

/// `fs` (docs/ipc/fs.md). Paths are absolute, UTF-8, in the session region at
/// (`offset`, `len`) of the request.
pub mod fs {
    /// Flags of `open` (request word 1).
    pub mod open {
        pub const WRITE: u64 = 1;
        pub const CREATE: u64 = 2;
        pub const TRUNCATE: u64 = 4;
        pub const APPEND: u64 = 8;
        /// With `CREATE`: fail with `Exists` if the file exists.
        pub const EXCLUSIVE: u64 = 16;
        /// ADR-41: may open a symbolic link itself (without, one is `Loop`): for its
        /// metadata and times only; not with `WRITE`.
        pub const LINK: u64 = 32;
    }
    /// `control` codes (request word 1).
    /// `offset` = new position, `len` = handle.
    pub const SEEK: u64 = 1;
    /// `offset` = size, `len` = handle (open for writing): the file's size becomes `offset`
    /// (any size, was 0 only); the position stays.
    pub const TRUNCATE: u64 = 2;
    /// Writes everything cached back to the disk.
    pub const SYNC: u64 = 3;
    /// Path at (`offset`, `len`).
    pub const MKDIR: u64 = 4;
    pub const RMDIR: u64 = 5;
    pub const UNLINK: u64 = 6;
    /// "old\0new" at (`offset`, `len`).
    pub const RENAME: u64 = 7;
    /// An `FsStat` at session offset 0.
    pub const STATFS: u64 = 8;
    /// Path at (`offset`, `len`); a `FileStat` at session offset 0.
    pub const STAT_PATH: u64 = 9;
    /// Test builds only (`fs --selftest`): `fs` panics, to test its restart.
    pub const CRASH: u64 = 99;
    /// Test builds only: `blk` panics with its next disk commands in flight, to
    /// test that `fs` and its callers go on.
    pub const BLK_CRASH: u64 = 98;
    /// Diagnosis (a reader waiting on a pipe for good): `len` = a pipe end. Reply:
    /// bytes buffered (bits 0-15), readers (16-23), writers (24-31), armed waits on the pipe
    /// (32-39), the caller's on this end (40-47), open handles on it (48-55), and the client
    /// number of a write end's holder, mod 256 (56-63; 255: none).
    pub const PIPE_STATE: u64 = 97;
    /// Diagnosis: how long `fs` took to act on `init`'s last `NOTIFY_CLIENTS`
    /// (ms, high 32 bits) and at most (ms, low 32), measured from `FsPage::ended_at_us`.
    pub const NOTIFY_DELAY: u64 = 96;
    /// A pipe (`PIPE_SIZE` bytes of buffer): its read and write handles, two u64 at session
    /// offset 0.
    pub const PIPE: u64 = 10;
    /// `len` = handle: a single-use token (reply) that gives another process its own handle to
    /// the same open file or pipe end (`REDEEM`). The token holds the object open until redeemed.
    pub const SHARE: u64 = 11;
    /// `offset` = token: the caller's own handle to the shared object (reply).
    pub const REDEEM: u64 = 12;
    /// `offset` = token: forgets a token that will not be redeemed (a failed spawn).
    pub const DROP_TOKEN: u64 = 13;
    /// Bytes in a pipe's buffer.
    /// 64 KiB (was 16): an SFTP packet of 32 KiB passes in one write.
    pub const PIPE_SIZE: usize = 64 << 10;

    pub const KIND_FILE: u8 = 1;
    pub const KIND_DIR: u8 = 2;
    /// ADR-41: a symbolic link. `fs` follows none: a path through one is `Loop`.
    pub const KIND_SYMLINK: u8 = 3;
    /// Directory records `read` returns: size u64, mtime u32, kind u8, name length u8,
    /// permission bits u16, uid u16, gid u16, inode number u32 (was padding), then
    /// the name; each record padded to 8 bytes.
    pub const DIRENT_HEADER: usize = 24;
    /// `offset` = permission bits; path at session offset 0, `len` bytes. Owner or root only.
    pub const CHMOD: u64 = 14;
    /// `offset` = uid | gid << 32; path at session offset 0, `len` bytes. Root only.
    pub const CHOWN: u64 = 15;
    /// `len` = handle; `offset` bit 0 sets the access time, bit 1 the modification
    /// time, from four u64 at session offset 0 (access s, ns, modification s, ns). Through a
    /// handle open for writing, or by the file's owner or root.
    pub const SET_TIMES: u64 = 16;
    pub const TIMES_ACCESS: u64 = 1;
    pub const TIMES_MODIFY: u64 = 2;
    /// `len` = handle; `offset` = `open::APPEND` or 0: whether every write goes to
    /// the end of the file.
    pub const SET_APPEND: u64 = 17;
    /// ADR-41: "target\0path" at (`offset`, `len`): a symbolic link at `path` holding
    /// `target` (at most `ext2::SYMLINK_MAX` bytes), as making a file there.
    pub const SYMLINK: u64 = 18;
    /// ADR-41: "old\0new" at (`offset`, `len`): a hard link `new` to the file (or symbolic
    /// link) `old`, on the same file system; not a directory. Only the file's owner or root,
    /// or a user who may read and write a plain file (Linux's `protected_hardlinks`).
    pub const LINK: u64 = 19;
    /// ADR-41: path at (`offset`, `len`): the target of that symbolic link at session offset
    /// 0; reply = its length. `BadRequest` if the path is not one.
    pub const READLINK: u64 = 20;
    /// ADR-64, root only, on an A/B disk: raw reads and writes of the slots'
    /// state and of the slot not running (`update`, `svcmgr`). `offset` = `SLOT_*` << 56 | the
    /// byte in that partition, `len` = bytes, both multiples of 4096, at most the session
    /// region, which holds the data (from offset 0). The running slot is never written.
    pub const SLOT_READ: u64 = 21;
    pub const SLOT_WRITE: u64 = 22;
    /// The partitions `SLOT_READ` and `SLOT_WRITE` reach: the slots' state (`slots` crate),
    /// the other slot's boot image, its system.
    pub const SLOT_STATE: u64 = 0;
    pub const SLOT_BOOT: u64 = 1;
    pub const SLOT_SYS: u64 = 2;
}

/// `stat`/`STAT_PATH`'s answer.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FileStat {
    pub size: u64,
    /// Seconds since the Unix epoch.
    pub mtime: u64,
    pub kind: u8,
    /// Permission bits (0o7777).
    pub perm: u16,
    pub uid: u32,
    pub gid: u32,
    /// the nanoseconds of `mtime`, and the access time.
    pub mtime_ns: u32,
    pub atime: u64,
    pub atime_ns: u32,
    /// the file's number in its file system, and which one (1 the disk, 2 `/tmp`).
    pub ino: u64,
    pub dev: u32,
    /// ADR-41: its names (hard links); was padding.
    pub links: u32,
}

/// `STATFS`'s answer, in bytes.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FsStat {
    pub total: u64,
    pub free: u64,
}

/// Page shared by `init` and `fs`: `init` sets bit `i` when process `i` ends and signals
/// `NOTIFY_CLIENTS`; `fs` closes that client's handles before a new process can reuse index `i`.
#[repr(C)]
pub struct FsPage {
    pub ended: [core::sync::atomic::AtomicU64; 4],
    /// Set by `init` (then a `NOTIFY_CLIENTS` signal): send `/sbin/net` again (`NET_IMAGE`).
    pub want_net: core::sync::atomic::AtomicU32,
    /// earlier diagnosis: when `init` last set a bit in `ended` (µs since boot); `fs`
    /// measures how long it took to act on it (`fs::NOTIFY_DELAY`).
    pub ended_at_us: core::sync::atomic::AtomicU64,
}

/// Page shared by `init` and `net`: clients that ended (their sockets close).
#[repr(C)]
pub struct NetPage {
    pub ended: [core::sync::atomic::AtomicU64; 4],
    /// the cards `init` starts a `nic` for (written before `net` starts).
    pub ports: core::sync::atomic::AtomicU32,
    /// the next local port `net` gives out (0: none yet), kept for the next `net`.
    /// A `net` started again from a random port reused ports the last one had just used, and
    /// the host's NAT (QEMU's slirp) still held those connections: its SYNs went unanswered.
    pub next_port: core::sync::atomic::AtomicU32,
}

/// ADR-35: a network card's driver (`nic`, one process per card) and `net` share a
/// region per card: a `NicPage`, then received frames (`nic` writes, `net` reads), then frames
/// to send (`net` writes, `nic` reads). Counters run free; a frame's slot is `counter % SLOTS`.
/// The region belongs to `init`, so it outlives either process starting again.
pub mod nic {
    /// Cards (ports) `net` handles.
    pub const MAX: usize = 4;
    /// Intel's PCI vendor, and the 82574L (QEMU's `e1000e`).
    pub const INTEL: u16 = 0x8086;
    pub const E1000E: u16 = 0x10d3;
    /// The 82576 (QEMU's `igb`).
    pub const IGB: u16 = 0x10c9;
    pub const SLOTS: u32 = 64;
    /// A slot: one Ethernet frame (at most 1514 bytes).
    pub const SLOT: usize = 2048;
    pub const RX: usize = super::PAGE;
    pub const TX: usize = RX + SLOTS as usize * SLOT;
    pub const SIZE: usize = TX + SLOTS as usize * SLOT;
    /// In `nic`: its card's region.
    pub const REGION: usize = 0x5b_0000_0000;
    /// In `nic` of a virtio-mmio card (`mmio=<address>`): the page holding its registers.
    pub const MMIO: usize = 0x5d_0000_0000;
    /// Bytes of one virtio-mmio transport (registers, then the device configuration at 0x100).
    pub const MMIO_SIZE: usize = 0x200;
    /// In `net`: card `i`'s region at `PORTS + i * STRIDE`.
    pub const PORTS: usize = 0x5c_0000_0000;
    pub const STRIDE: usize = 1 << 20;
    /// `net`'s notification bit for card `i`: `NOTIFY_FIRST << i` (frames in, link change).
    pub const NOTIFY_FIRST: u64 = 256;
    /// `nic`'s notification bit: frames to send.
    pub const NOTIFY_TX: u64 = 256;
    /// Test builds: send from `NicPage::attack`, outside the card's zone.
    pub const NOTIFY_ATTACK: u64 = super::NOTIFY_ATTACK;
    /// In `net`: a send cap to card `i`'s `nic` notification at `CAP_FIRST + i`.
    pub const CAP_FIRST: usize = 26;
    /// In `nic`: a send cap to `net`'s notification (its card's bit).
    pub const CAP_NET: usize = 26;
}

/// ADR-48: the disk's driver (`blk`) and `fs` share the disk region (`init`'s, at
/// `DMA` in both: the driver's queues, then `fs`'s cache, which the disk reads and writes
/// directly) and a `BlkPage` of requests at `PAGE_AT`. Both outlive either process starting
/// again: a new `blk` sends the controller every request submitted and not done.
pub mod blk {
    /// Request slots: the NVMe queue's commands (32 entries hold 31).
    pub const REQS: usize = 31;
    /// Pages per request: 64 KiB.
    pub const PAGES: usize = 16;
    pub const PAGE_AT: usize = 0x40_0008_0000;
    /// In each: a send cap to the other's notification (slot 2 is free since ADR-47).
    pub const CAP_PEER: usize = 2;
    /// `blk`'s notification bit: requests submitted.
    pub const NOTIFY_REQ: u64 = 256;
    /// `fs`'s notification bit: requests done, or a new `blk` is ready.
    pub const NOTIFY_DONE: u64 = 256;
    pub const READ: u32 = 0;
    pub const WRITE: u32 = 1;
    /// no data (`len` 0): the writes done before it are durable once it is done.
    pub const FLUSH: u32 = 2;
}

/// One request of a `BlkPage`: `len` bytes between disk block `lba` and the region's pages
/// `pages[..len.div_ceil(PAGE)]` (in pages from the region's start).
#[repr(C)]
pub struct BlkReq {
    pub op: core::sync::atomic::AtomicU32,
    pub len: core::sync::atomic::AtomicU32,
    pub lba: core::sync::atomic::AtomicU64,
    /// Set by `blk` before `done`: 0, or the NVMe status the command failed with.
    pub status: core::sync::atomic::AtomicU32,
    pub pages: [core::sync::atomic::AtomicU32; blk::PAGES],
}

/// The page `blk` and `fs` share. A request's bit goes: `submitted` (`fs`, after filling it),
/// `done` (`blk`, after `status`), then `fs` clears `submitted` and only then `done`, so `blk`
/// never sees it submitted and not done again until `fs` reuses it.
#[repr(C)]
pub struct BlkPage {
    /// Set by `init`: the disk region's physical address and size.
    pub dma_pa: core::sync::atomic::AtomicU64,
    pub dma_len: core::sync::atomic::AtomicU64,
    /// Bumped by `blk` each time the controller is ready (0: never yet); the fields below it
    /// are written before.
    pub generation: core::sync::atomic::AtomicU32,
    pub block_size: core::sync::atomic::AtomicU32,
    pub blocks: core::sync::atomic::AtomicU64,
    /// The controller's model, ASCII, space padded.
    pub model: [core::sync::atomic::AtomicU64; 5],
    pub submitted: core::sync::atomic::AtomicU32,
    pub done: core::sync::atomic::AtomicU32,
    /// Test builds: `fs` asks `blk` to crash (`fs::BLK_CRASH`).
    pub crash: core::sync::atomic::AtomicU32,
    /// Test builds (`init::DMA_TEST`): a physical address `blk` asks its disk to
    /// read into, which `dmaguard` must refuse (`NOTIFY_ATTACK`).
    pub attack: core::sync::atomic::AtomicU64,
    pub reqs: [BlkReq; blk::REQS],
}

const _: () = assert!(core::mem::size_of::<BlkPage>() <= PAGE);

/// The first page of a card's shared region (`nic`).
#[repr(C)]
pub struct NicPage {
    /// Bumped by `nic` each time it starts, once the card is set up (0: not yet).
    pub generation: core::sync::atomic::AtomicU32,
    /// 1: the link is up.
    pub link: core::sync::atomic::AtomicU32,
    /// The card's MAC address in the low 48 bits.
    pub mac: core::sync::atomic::AtomicU64,
    pub rx_head: core::sync::atomic::AtomicU32,
    pub rx_tail: core::sync::atomic::AtomicU32,
    pub tx_head: core::sync::atomic::AtomicU32,
    pub tx_tail: core::sync::atomic::AtomicU32,
    /// `net` found no room to send: `nic` signals it once it has taken frames.
    pub tx_full: core::sync::atomic::AtomicU32,
    pub rx_len: [core::sync::atomic::AtomicU16; nic::SLOTS as usize],
    pub tx_len: [core::sync::atomic::AtomicU16; nic::SLOTS as usize],
    /// Test builds (`init::DMA_TEST`): a physical address `nic` asks its card to
    /// send from, which `dmaguard` must refuse.
    pub attack: core::sync::atomic::AtomicU64,
}

/// ADR-49: the USB host's process (`usb`: xHCI, HID) hands keyboard and pointer
/// input to `ui` through a `HidPage` at `PAGE_AT` in both, `init`'s, so it outlives either
/// starting again. One writer (`usb`: `head`), one reader (`ui`: `tail`); `usb` rings `ui`
/// (`NOTIFY_USB`) after it moves `head`.
pub mod usb {
    pub const PAGE_AT: usize = 0x40_0009_0000;
    /// Events the ring holds; more while `ui` is behind are dropped (counted in `dropped`).
    pub const EVENTS: usize = 64;
    /// In `usb`: a send cap to `ui`'s notification (`NOTIFY_USB`).
    pub const CAP_UI: usize = 2;
    /// `HidEvent::kind`: typed bytes, the low `len` bytes of `data`.
    pub const KEYS: u32 = 1;
    /// `control` codes (USB pipes, `docs/ipc/usb.md`), root only. `LIST`: a `DEVICE_LEN`-byte
    /// record per device in the session; reply: how many.
    pub const LIST: u64 = 1;
    /// `offset` = slot | endpoint << 8 (bit 7 of the endpoint: IN) | timeout in ms << 16 (0:
    /// none), `len` = bytes (at most `TRANSFER_MAX`): OUT sends the session's first `len`
    /// bytes, IN receives into it. Reply, once the transfer ended: the bytes moved; `TimedOut`
    /// (the transfer was cancelled), `Stalled`. Not on a HID device (`usb`'s own).
    pub const TRANSFER: u64 = 2;
    /// `offset` = slot | endpoint << 8: after `Stalled`, clears the halt at both ends (the
    /// controller's endpoint, and CLEAR_FEATURE(ENDPOINT_HALT) to the device).
    pub const CLEAR_HALT: u64 = 3;
    /// a class request to an interface on endpoint 0 (`bmRequestType` 0x21 or 0xa1:
    /// mass storage's Get Max LUN, Bulk-Only reset): `offset` = slot, `len` = the data stage's
    /// bytes (at most `CONTROL_MAX`). The session holds the 8-byte setup packet, then the data
    /// (sent, or received in its place). Reply: the data stage's bytes. Standard requests stay
    /// `usb`'s.
    pub const CONTROL: u64 = 4;
    pub const CONTROL_MAX: usize = 4096;
    /// The most one `TRANSFER` moves on a bulk endpoint; 4 KiB on an interrupt one.
    pub const TRANSFER_MAX: usize = 64 << 10;
    /// A `LIST` record: slot, port, class, subclass, protocol, endpoints (n ≤ 4), 2 zero
    /// bytes, vendor and product (u16 LE), 4 zero bytes; then per endpoint its address,
    /// attributes and max packet size (u16 LE).
    pub const DEVICE_LEN: usize = 32;
    /// `HidEvent::kind`: a pointer report: `data` = x << 32 | y, `len` = buttons | wheel << 8
    /// (as `i8`), `max` = the device's x << 32 | y range.
    pub const POINTER: u32 = 2;
}

/// One input event (`usb::KEYS`, `usb::POINTER`).
#[repr(C)]
#[derive(Default)]
pub struct HidEvent {
    /// When the controller's interrupt came (µs, the counter every process reads): input
    /// latency is measured from it.
    pub at_us: core::sync::atomic::AtomicU64,
    pub kind: core::sync::atomic::AtomicU32,
    pub len: core::sync::atomic::AtomicU32,
    pub data: core::sync::atomic::AtomicU64,
    pub max: core::sync::atomic::AtomicU64,
}

#[repr(C)]
pub struct HidPage {
    /// Events written (`usb`), events read (`ui`); slot `n % EVENTS`.
    pub head: core::sync::atomic::AtomicU32,
    pub tail: core::sync::atomic::AtomicU32,
    pub dropped: core::sync::atomic::AtomicU32,
    pub events: [HidEvent; usb::EVENTS],
    /// Set by `init`: programs connected to `usb` that ended (bit = process
    /// index), with a `NOTIFY_CLIENTS` signal to `usb`.
    pub ended: [core::sync::atomic::AtomicU64; 4],
    /// Test builds (`init::DMA_TEST`): a physical address `usb` asks its
    /// controller to read into, which `dmaguard` must refuse (`NOTIFY_ATTACK`).
    pub attack: core::sync::atomic::AtomicU64,
}

const _: () = assert!(core::mem::size_of::<HidPage>() <= PAGE);

/// ADR-51: `dmaguard`, the one process that programs DMA. A driver (`nic`, `blk`,
/// `usb`, `devices`' virtio-rng, `ui`'s ramfb) maps its device's registers read-only and asks
/// `dmaguard` (`CAP_GUARD`, badged with its process index) for every write that can start or
/// aim DMA. `init` describes each driver in a `Window` of the `Table` and maps the driver's
/// zones and registers into `dmaguard`'s window for it.
pub mod dmaguard {
    use core::sync::atomic::{AtomicU32, AtomicU64};

    /// Drivers: their send cap to `dmaguard`.
    pub const CAP_GUARD: usize = 14;
    /// Drivers: their control zone, read-only (rings, contexts, completion queues).
    pub const CONTROL: usize = 0x53_0000_0000;
    pub const CONTROL_SIZE: usize = 256 << 10;

    /// The control zone a class needs (a power of two, at most `CONTROL_SIZE`): virtio's queues
    /// and NVMe's take a few pages, xHCI's four objects a device and its scratchpad more.
    pub const fn control_size(class: u64) -> usize {
        match class {
            XHCI => CONTROL_SIZE,
            RAMFB => super::PAGE,
            _ => 32 << 10,
        }
    }

    /// `dmaguard`: `init`'s `Table` (read-only), and the `Reports` page it writes for `init`.
    pub const TABLE_AT: usize = 0x40_000a_0000;
    pub const REPORTS_AT: usize = 0x40_000b_0000;
    /// `dmaguard`: driver `i`'s window at `WINDOWS + i * WINDOW`: its data zone at `W_DATA`,
    /// control zone at `W_CONTROL`, BAR `b` at `W_BAR + b * BAR_SPAN`, PCI configuration page
    /// at `W_CONFIG`.
    pub const WINDOWS: usize = 0x70_0000_0000;
    pub const WINDOW: usize = 1 << 30;
    pub const W_DATA: usize = 0;
    pub const W_CONTROL: usize = 0x1000_0000;
    pub const W_BAR: usize = 0x2000_0000;
    pub const BAR_SPAN: usize = 0x100_0000;
    pub const W_CONFIG: usize = 0x3000_0000;
    pub const DRIVERS: usize = 8;
    /// BAR slots: the six PCI BARs, then a virtio-mmio card's or fw-cfg's page.
    pub const BARS: usize = 7;
    pub const BAR_MMIO: usize = 6;

    /// Device classes (`Window::class`).
    pub const VIRTIO_PCI: u64 = 1;
    pub const VIRTIO_MMIO: u64 = 2;
    pub const NVME: u64 = 3;
    pub const XHCI: u64 = 4;
    pub const RAMFB: u64 = 5;
    /// Intel 82574L (`e1000e`).
    pub const E1000: u64 = 6;
    /// Intel 82576 (`igb`).
    pub const IGB: u64 = 7;
    /// an SD host controller (SDHCI, ADMA2), `blk`'s when there is no NVMe.
    pub const SDHCI: u64 = 8;

    /// Requests on `CAP_GUARD` (`Request::handle`).
    /// The control zone's physical address.
    pub const CONTROL_PA: u64 = 1;
    /// A control object: `offset` = kind (`dmacheck`), `len` = bytes, and above bit 32 the
    /// offset + 1 of the driver's shadow of it in its data zone (0: none; NVMe's queues and PRP
    /// lists). Reply: its offset in the control zone (zeroed, page aligned).
    pub const OBJECT: u64 = 2;
    /// A register write: `offset` = BAR slot << 32 | register offset, `len` = the value;
    /// `REG | width << 8` (1, 2, 4 or 8 bytes).
    pub const REG: u64 = 3;
    /// A PCI configuration write: `offset` = register offset, `len` = 32-bit value.
    pub const CONFIG: u64 = 4;
    /// Shadow entries to the device: `offset` = the object's offset, `len` per class.
    pub const SYNC: u64 = 5;
    /// `ui`: show the framebuffer at `offset` bytes into its data zone, `len` = width << 32 |
    /// height (XRGB8888).
    pub const RAMFB_SHOW: u64 = 6;
    /// `init` only: driver window `offset` ends; `dmaguard` forgets it before `init` unmaps it.
    pub const DROP: u64 = 7;
    /// several `REG` and `SYNC` requests in one, in order: `BATCH_MAX` entries at
    /// most at `offset` in the driver's data zone (`len` of them), each `BATCH_ENTRY` bytes:
    /// the request's `handle`, `offset` and `len`. Each is checked as if sent alone; the first
    /// refused stops the batch.
    pub const BATCH: u64 = 8;
    pub const BATCH_ENTRY: usize = 24;
    pub const BATCH_MAX: usize = 128;

    /// `dmaguard`: its send cap to `init`'s notification, badged `NOTIFY_REPORT`.
    pub const CAP_REPORT: usize = 15;
    /// `init`'s signal bit (its own notification): a new record in `Reports`.
    pub const NOTIFY_REPORT: u64 = 1 << 48;

    /// One driver, as `init` gave it to `dmaguard`.
    #[repr(C)]
    pub struct Window {
        /// The driver's process index + 1; 0: free.
        pub client: AtomicU64,
        /// Bumped each time the window is given to a new driver.
        pub generation: AtomicU64,
        pub class: AtomicU64,
        pub data_pa: AtomicU64,
        pub data_len: AtomicU64,
        pub control_pa: AtomicU64,
        /// Its length (`control_size` of the class).
        pub control_len: AtomicU64,
        /// Physical address and length of each mapped BAR slot (0: not mapped). `BAR_MMIO`: the
        /// page is mapped; `bar_pa` is the transport's address in it.
        pub bar_pa: [AtomicU64; BARS],
        pub bar_len: [AtomicU64; BARS],
        /// The PCI configuration page is mapped at `W_CONFIG`.
        pub config: AtomicU64,
        /// ADR-59: its PCI function's SMMU StreamID + 1 (bus 0: the requester ID,
        /// `bdf`); 0: none.
        pub stream: AtomicU64,
    }

    #[repr(C)]
    pub struct Table {
        pub windows: [Window; DRIVERS],
        /// ADR-59: the memory `sysinit` gave for the SMMU's tables and queues, at
        /// `SMMU_MEM_AT` (`smmu_pages` pages, 0: no SMMU), and its registers at `SMMU_REGS_AT`.
        pub smmu_pa: AtomicU64,
        pub smmu_pages: AtomicU64,
        /// Test builds (`dmatest smmu`, ADR-59): window + 1 whose refused NVMe I/O commands
        /// `dmaguard` lets through, as if it had a bug, so that only the SMMU stops the device.
        pub bypass: AtomicU64,
    }

    /// A refused request: window, `dmacheck::Denied` as a number, and the value refused.
    #[repr(C)]
    pub struct Report {
        pub window: AtomicU32,
        pub what: AtomicU32,
        pub value: AtomicU64,
    }

    pub const REPORTS: usize = 32;

    #[repr(C)]
    pub struct Reports {
        /// Records written (`dmaguard`) and read (`init`); slot `n % REPORTS`.
        pub head: AtomicU32,
        pub tail: AtomicU32,
        pub records: [Report; REPORTS],
        /// the SMMU as `dmaguard` left it (`SMMU_*`).
        pub smmu: AtomicU32,
    }

    /// `Reports::smmu`: no SMMU, translating, or it would not start (DMA then stays blocked).
    pub const SMMU_NONE: u32 = 0;
    pub const SMMU_ON: u32 = 1;
    pub const SMMU_FAILED: u32 = 2;
    /// `dmaguard`: the SMMUv3's registers (its two 64 KiB pages) and the memory for its tables.
    pub const SMMU_REGS_AT: usize = 0x68_0000_0000;
    pub const SMMU_REGS_LEN: usize = 0x2_0000;
    pub const SMMU_MEM_AT: usize = 0x69_0000_0000;
    /// The stream table (bus 0: 256 entries, 16 KiB, and as much again to align it), the command
    /// and event queues, and `SMMU_TABLES` stage-2 tables for each window.
    pub const SMMU_TABLES: usize = 8;
    pub const SMMU_PAGES: usize = 8 + 2 + DRIVERS * SMMU_TABLES;

    const _: () = assert!(core::mem::size_of::<Table>() <= super::PAGE);
    const _: () = assert!(core::mem::size_of::<Reports>() <= super::PAGE);
}

/// ADR-62: the A/B disk's GPT partition types, in GPT byte order (the first three
/// fields little-endian). `xtask` and `boot/chooser` have the same values.
pub mod disk {
    /// The data (ext3, journaled): `/`, but for the system's directories.
    pub const DATA: [u8; 16] = [
        0x7a, 0xda, 0x05, 0x5e, 0x6e, 0x6d, 0x6b, 0x4c, 0x9a, 0x3a, 0x00, 0x00, 0x00, 0x00, 0x0d,
        0x01,
    ];
    /// The system slots (ext2, read-only at run time): `/bin`, `/sbin`, `/usr`.
    pub const SYS_A: [u8; 16] = [
        0x00, 0x5a, 0x05, 0x5e, 0x6e, 0x6d, 0x6b, 0x4c, 0x9a, 0x3a, 0x00, 0x00, 0x00, 0x00, 0x0a,
        0x01,
    ];
    pub const SYS_B: [u8; 16] = [
        0x00, 0x5b, 0x05, 0x5e, 0x6e, 0x6d, 0x6b, 0x4c, 0x9a, 0x3a, 0x00, 0x00, 0x00, 0x00, 0x0b,
        0x01,
    ];
    /// The slots' state (raw): which one runs, which one is tried.
    pub const STATE: [u8; 16] = [
        0xa7, 0x57, 0x05, 0x5e, 0x6e, 0x6d, 0x6b, 0x4c, 0x9a, 0x3a, 0x00, 0x00, 0x00, 0x00, 0x05,
        0x01,
    ];
    /// The boot images (raw: the elfloader's EFI image) the chooser starts.
    pub const BOOT_A: [u8; 16] = [
        0x9e, 0x3e, 0x6c, 0x6f, 0x8a, 0x2b, 0x1d, 0x4b, 0x9c, 0x55, 0x5e, 0x05, 0xb0, 0x07, 0x0a,
        0x01,
    ];
    pub const BOOT_B: [u8; 16] = [
        0x9e, 0x3e, 0x6c, 0x6f, 0x8a, 0x2b, 0x1d, 0x4b, 0x9c, 0x55, 0x5e, 0x05, 0xb0, 0x07, 0x0b,
        0x01,
    ];
}

/// The programs' default `PATH`. ADR-62: `/bin` is the read-only system slot's;
/// programs installed on the machine go to `/usr/local/bin`, on the data partition.
pub const PATH: &str = "/usr/local/bin:/bin";

/// Where `net` maps its `NetPage`.
pub const NET_PAGE: usize = 0x40_0006_0000;

/// `control` codes of `net` (`docs/ipc/net.md`). Addresses are IPv4 in host order;
/// `ip << 16 | port` packs an endpoint. Sockets are handles: `read`, `write`, `close` as for
/// files.
pub mod net {
    /// Addresses are `SockAddr`s in the session region (IPv6).
    /// A `SockAddr` at session offset 0, `len` = timeout in ms (0: 10 s). Reply when
    /// connected: the handle.
    pub const TCP_CONNECT: u64 = 1;
    /// `offset` = port (below 1024: root only). Reply: a listening handle.
    pub const TCP_LISTEN: u64 = 2;
    /// `len` = listening handle. Reply when a client connects: its handle; the client's
    /// `SockAddr` at session offset 0.
    pub const ACCEPT: u64 = 3;
    /// `offset` = port (0: any free port). Reply: a UDP handle.
    pub const UDP_BIND: u64 = 4;
    /// The destination `SockAddr` at session offset 0, the data from `DATA`; `len` = handle
    /// << 32 | bytes.
    pub const SEND_TO: u64 = 5;
    /// `len` = handle << 32 | room. Reply when a datagram arrives: its length; the sender's
    /// `SockAddr` at session offset 0, the data from `DATA`.
    pub const RECV_FROM: u64 = 6;
    /// Host name at session offset 0, `len` bytes. Reply: how many addresses; they are
    /// `SockAddr`s (port 0) from session offset 0 (DNS, or an address as is).
    pub const RESOLVE: u64 = 7;
    /// `offset` = IPv4 address, `len` = sequence number. Reply when the echo reply arrives:
    /// the round trip in µs; `TimedOut` after 5 s.
    pub const PING: u64 = 8;
    /// A `NetInfo` at session offset 0.
    pub const INFO: u64 = 9;
    /// `offset` = ms (0: none), `len` = handle: later `read`s and `accept`s fail with
    /// `TimedOut` after that long.
    pub const SET_TIMEOUT: u64 = 10;
    /// `offset` = value, `len` = option << 32 | handle (`opt::*`).
    pub const SET_OPTION: u64 = 11;
    /// `offset` = `shut::*`, `len` = handle.
    pub const SHUTDOWN: u64 = 12;
    /// `len` = handle: its local / remote `SockAddr` at session offset 0.
    pub const LOCAL_ADDR: u64 = 13;
    pub const PEER_ADDR: u64 = 14;
    /// Every open socket, as `SockInfo`s from session offset 0. Reply: how many (`ss`).
    pub const SOCKETS: u64 = 15;
    /// `IfInfo`s from offset 0; reply: how many.
    pub const IFACES: u64 = 16;
    /// `RouteInfo`s from offset 0; reply: how many.
    pub const ROUTES: u64 = 17;
    /// `NeighInfo`s from offset 0; reply: how many.
    pub const NEIGH: u64 = 18;
    /// Root: a `SockAddr` at offset 0 whose `port` is the prefix length; `len` = interface.
    pub const ADDR_ADD: u64 = 19;
    pub const ADDR_DEL: u64 = 20;
    /// Root: the destination `SockAddr` at offset 0 (`port` = prefix length; prefix 0 =
    /// default), the gateway `SockAddr` at offset 24; `len` = interface.
    pub const ROUTE_ADD: u64 = 21;
    pub const ROUTE_DEL: u64 = 22;
    /// The host name at offset 0; reply: its length.
    pub const HOSTNAME: u64 = 23;
    /// Root: the new host name at offset 0, `len` bytes.
    pub const SET_HOSTNAME: u64 = 24;
    /// the resolver's servers, `SockAddr`s from offset 0; reply: how many (`dig`).
    pub const DNS_SERVERS: u64 = 25;
    /// `traceroute`: a `SockAddr` at offset 0 (the destination; `port` 0 for ICMP echo, else
    /// the UDP port), `len` = hop limit. Reply when someone answers (or `TimedOut` after 3 s):
    /// `kind << 48 | µs`; the answerer's `SockAddr` at offset 0. `kind`: `trace::*`.
    pub const TRACE: u64 = 26;
    /// Root (`capture`): a `CaptureFilter` at offset 0 starts capturing; `len` = 0 stops.
    pub const CAPTURE: u64 = 27;
    /// Root: waits (at most `offset` ms) for captured frames; reply: bytes of pcap records
    /// (header, then the frame) from offset 0, as many as fit; 0 after the time.
    pub const CAPTURE_READ: u64 = 28;
    /// Root (`fw`): the text of `/etc/firewall` at offset 0, `len` bytes, becomes the
    /// rules (the UDP flows stay); reply: how many rules; `BadRequest` if it does not parse.
    pub const FW_LOAD: u64 = 29;
    /// Root: the rules as text (defaults, then one rule a line with its hits, then how many
    /// packets and calls were blocked) at offset 0; reply: its length.
    pub const FW_LIST: u64 = 30;
    /// ADR-44, root: a packet-filter plugin's host (`/bin/wasm --netfilter`). The
    /// first call attaches it (`len`: bit 0 set for `--fail closed`, the caller's PID from bit
    /// 32), each call then hands back the verdicts of the batch it got: `offset` = the batch's
    /// `seq` << 32 | how many records it judged (in place, `filter::Record::verdict`). Reply
    /// when frames wait: a batch at session offset 0 (`filter::Header`, then the records);
    /// `Closed` once detached. `Exists`: another plugin is attached.
    pub const FILTER_WAIT: u64 = 40;
    /// Root (`fw plugin unload`): the plugin goes; what it held gets its default.
    pub const FILTER_DETACH: u64 = 41;
    /// Root (`fw plugin list`): the plugin's state as text at offset 0; reply: its length;
    /// `NotFound` if none is attached.
    pub const FILTER_STATUS: u64 = 42;

    /// ADR-44: the batches `net` hands a packet-filter plugin.
    pub mod filter {
        /// Bytes of each frame a plugin sees: Ethernet, IP and TCP/UDP headers.
        pub const HEAD: usize = 128;
        /// A batch: `Header`, then up to `MAX` `Record`s.
        pub const MAX: usize = (super::super::SHM_NET_SIZE - core::mem::size_of::<Header>())
            / core::mem::size_of::<Record>();
        /// `Record::dir`.
        pub const IN: u8 = 0;
        pub const OUT: u8 = 1;
        /// `Record::verdict`.
        pub const PASS: u8 = 0;
        pub const DROP: u8 = 1;
        /// Passed, and logged by `net`.
        pub const MARK: u8 = 2;

        #[repr(C)]
        #[derive(Clone, Copy, Debug, Default)]
        pub struct Header {
            pub count: u32,
            /// Which batch: handed back with the verdicts (a late answer is ignored).
            pub seq: u32,
            /// The monotonic clock when the batch was made, in µs.
            pub now_us: u64,
        }

        #[repr(C)]
        #[derive(Clone, Copy, Debug)]
        pub struct Record {
            pub dir: u8,
            /// The plugin's answer; `PASS` until it writes one.
            pub verdict: u8,
            /// The frame's whole length (`head` holds at most `HEAD` of it).
            pub len: u16,
            pub _pad: u32,
            pub head: [u8; HEAD],
        }
    }

    pub mod trace {
        /// A router on the way (ICMP time exceeded).
        pub const HOP: u64 = 1;
        /// The destination (port unreachable or echo reply).
        pub const REACHED: u64 = 2;
        /// Someone said it cannot be reached (another unreachable).
        pub const UNREACHABLE: u64 = 3;
    }
    /// Where `SEND_TO` and `RECV_FROM` data starts in the session region.
    pub const DATA: usize = core::mem::size_of::<super::SockAddr>();

    pub mod opt {
        /// 1: send small writes at once (no Nagle).
        pub const NODELAY: u64 = 1;
        /// Keep-alive interval in ms (0: off).
        pub const KEEPALIVE: u64 = 2;
        /// 1: calls that would wait fail with `WouldBlock` instead.
        pub const NONBLOCK: u64 = 3;
    }

    pub mod shut {
        pub const READ: u64 = 1;
        pub const WRITE: u64 = 2;
        pub const BOTH: u64 = 3;
    }
}

/// A socket address in `net`'s requests: IPv4 (`family` 4, the first 4 bytes of
/// `addr`) or IPv6 (6).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SockAddr {
    pub family: u16,
    pub port: u16,
    /// IPv6 scope (interface) for link-local addresses.
    pub scope: u32,
    pub addr: [u8; 16],
}

/// One socket in `net::SOCKETS`'s answer (`ss`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SockInfo {
    /// `sock::*`.
    pub kind: u8,
    /// TCP: smoltcp's state (0 closed .. 10 time-wait, see `docs/ipc/net.md`); 0 otherwise.
    pub state: u8,
    /// The owner's process index (`ProcInfo::index`).
    pub client: u16,
    pub local: SockAddr,
    pub remote: SockAddr,
}

/// One interface in `net::IFACES`'s answer (`ip link`, `ip addr`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct IfInfo {
    /// `eth0`... (NUL-padded).
    pub name: [u8; 8],
    pub mac: [u8; 6],
    /// 1: link up.
    pub link: u8,
    pub _pad: u8,
    pub mtu: u16,
    pub naddr: u16,
    pub _pad2: u32,
    pub rx_packets: u64,
    pub tx_packets: u64,
    pub addrs: [IfAddr; 8],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct IfAddr {
    /// 4 or 6.
    pub family: u8,
    pub prefix: u8,
    /// `ifaddr::*`.
    pub flags: u8,
    pub _pad: u8,
    pub addr: [u8; 16],
}

pub mod ifaddr {
    pub const DHCP: u8 = 1;
    /// From `/etc/network` or `ip addr add`.
    pub const STATIC: u8 = 2;
    /// IPv6 stateless autoconfiguration.
    pub const SLAAC: u8 = 4;
    pub const LINK_LOCAL: u8 = 8;
    pub const LOOPBACK: u8 = 16;
}

/// One route in `net::ROUTES`'s answer (`ip route`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct RouteInfo {
    pub family: u8,
    pub prefix: u8,
    pub iface: u8,
    /// 1: through a gateway; 2: the directly connected network of an address.
    pub flags: u8,
    pub dest: [u8; 16],
    pub gateway: [u8; 16],
    /// The source address used (connected routes).
    pub src: [u8; 16],
}

/// One neighbour in `net::NEIGH`'s answer (`ip neigh`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct NeighInfo {
    pub family: u8,
    pub iface: u8,
    pub mac: [u8; 6],
    pub addr: [u8; 16],
    /// Seconds since it was last heard.
    pub age: u32,
}

/// `net::CAPTURE`'s filter: every field set must match (`0`: any).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct CaptureFilter {
    /// `capture::*`.
    pub proto: u8,
    pub _pad: [u8; 3],
    pub port: u16,
    pub _pad2: u16,
    /// Source or destination (`family` 0: any).
    pub host: SockAddr,
}

pub mod capture {
    pub const TCP: u8 = 1;
    pub const UDP: u8 = 2;
    pub const ICMP: u8 = 3;
    pub const ARP: u8 = 4;
}

pub mod sock {
    pub const TCP: u8 = 1;
    pub const LISTEN: u8 = 2;
    pub const UDP: u8 = 3;
}

/// `net::INFO`'s answer.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct NetInfo {
    pub mac: [u8; 6],
    /// 1: link up.
    pub link: u8,
    /// 1: address from DHCP, 2: static (`/etc/network`), 0: none yet.
    pub config: u8,
    pub ip: u32,
    pub prefix: u8,
    pub gateway: u32,
    pub dns: u32,
    pub rx_packets: u64,
    pub tx_packets: u64,
    /// IPv6 addresses (link-local, SLAAC; unused ones are zero) and their prefix
    /// lengths, and the IPv6 DNS server from the routers' advertisements (RDNSS).
    pub ip6: [[u8; 16]; 4],
    pub prefix6: [u8; 4],
    pub dns6: [u8; 16],
}

/// `init`'s system log: a fixed 64 KiB ring that `init` appends its log records to
/// and `fs` drains, a batch at a time, into `/var/log/system.log` (signalled with `NOTIFY_LOG`).
/// The counters only grow; a byte's place is `counter % LOG_RING`.
#[repr(C)]
pub struct LogRing {
    pub head: core::sync::atomic::AtomicU64,
    pub tail: core::sync::atomic::AtomicU64,
    pub data: [u8; LOG_RING],
}

pub const LOG_PAGES: usize = 16;
pub const LOG_RING: usize = LOG_PAGES * PAGE - 16;
/// Where `fs` maps the `LogRing`.
pub const LOG: usize = 0x40_0005_0000;

/// Where `fs` maps its `FsPage`.
pub const FS_PAGE: usize = 0x40_0003_0000;

/// Fields of `devices::PCI_INFO`.
pub mod pci {
    /// bdf | vendor << 16 | device << 32 | GIC SPI of INTx << 48 (0 = no interrupt pin).
    pub const FIELD_ID: u64 = 0;
    /// class << 16 | subclass << 8 | programming interface.
    pub const FIELD_CLASS: u64 = 1;
    /// + k: bus address of memory BAR k (0 = none).
    pub const FIELD_BAR: u64 = 2;
    /// + k: size of BAR k in bytes.
    pub const FIELD_BAR_LEN: u64 = 8;
    pub const FIELDS: u64 = 16;
}

/// One PCI function, as `libos::sys::pci_devices` assembles it from `PCI_INFO`.
#[derive(Clone, Copy, Debug, Default)]
pub struct PciInfo {
    /// device << 3 | function (bus 0).
    pub bdf: u16,
    pub vendor: u16,
    pub device: u16,
    pub irq: u16,
    pub class: u32,
    pub bar: [u64; 6],
    pub bar_len: [u64; 6],
}

/// `control` codes of `ui` (on the stdin handle).
pub mod ui {
    /// `offset` = 1: raw input (no echo, no line editing, every byte delivered, Ctrl+C included);
    /// 0: lines (the default).
    pub const RAW: u64 = 1;
    /// Raw mode: the number of typed bytes waiting (never blocks).
    pub const PENDING: u64 = 2;
    /// The next pointer event, waiting for one: x | y << 16 | buttons << 32 |
    /// wheel (i8) << 40, in screen pixels; buttons: bit 0 left, 1 right, 2 middle.
    pub const MOUSE: u64 = 3;
    /// a surface of `offset` = width | height << 16 | x << 32 | y << 48 pixels
    /// (XRGB8888, `width * 4` bytes a row) at `abi::SURFACE`, charged to the caller, with its
    /// handle in `CAP_SURFACE`; replaces the caller's previous one. On top, with the focus.
    /// on the desktop it is a window titled by the `len` bytes at the start of the
    /// session region; x = y = `AUTO` places it.
    pub const SURFACE: u64 = 4;
    pub const AUTO: u16 = 0xffff;
    /// The screen size: width | height << 16.
    pub const SCREEN: u64 = 5;
    /// Root only: sets the screen size to `offset` = width | height << 16 (`login` does, from
    /// `/etc/ui`).
    pub const MODE: u64 = 6;
    /// On the surface handle: shows `offset` = x | y << 16 | width << 32 | height << 48 of the
    /// surface (its pixels changed). Replies once the screen shows them.
    pub const DAMAGE: u64 = 7;
    /// On the surface handle, `read` replies with its next event, waiting for one: kind
    /// (`EV_*`) << 56 | data. Pointer events are as `MOUSE`, with x and y (i16) relative to
    /// the surface. `close` removes the surface.
    pub const SURFACE_HANDLE: u64 = 3;
    pub const EV_POINTER: u64 = 0;
    /// A byte typed while the window has the focus (keys as terminal bytes, as on stdin);
    /// bit 8: the last byte of one key press.
    pub const EV_KEY: u64 = 1;
    /// The user resized the window: width | height << 16. The program makes its surface again
    /// at that size (`SURFACE`), or keeps the old one.
    pub const EV_RESIZE: u64 = 2;
    /// The user closed the window: the program should end (after asking to save, say). After
    /// 3 s `ui` offers to end it.
    pub const EV_CLOSE: u64 = 3;
    /// Once a second while `TICKS` is on.
    pub const EV_TICK: u64 = 4;
    /// On the surface handle: `offset` 1 asks for `EV_TICK` events, 0 stops them.
    pub const TICKS: u64 = 8;
    /// On stdin: opens a Terminal window titled by the `len` bytes at the start of
    /// the session region. Reply: its terminal, for `SpawnHeader::tty`. The window closes when
    /// the caller ends; closing it ends reads and writes on it with `Closed`.
    pub const TTY_OPEN: u64 = 9;
    /// On stdin: the desktop for the session the caller leads. The `len` bytes at the start
    /// of the session region: the user's name, then one menu entry a line. `len` 0 leaves it.
    pub const DESKTOP: u64 = 10;
    /// On stdin, for the session leader: waits for what the user asks of the desktop:
    /// `REQ_*` | menu entry << 8.
    pub const NEXT_REQUEST: u64 = 11;
    pub const REQ_LAUNCH: u64 = 1;
    pub const REQ_LOGOUT: u64 = 2;
    pub const REQ_SHUTDOWN: u64 = 3;
    pub const REQ_REBOOT: u64 = 4;
    /// On stdin, root only (`login`): asks in the login screen for one field. The `len` bytes
    /// at the start of the session region: label, newline, message (may be empty); `offset`
    /// bit 0: secret (shown as dots). Reply: the answer's length, the answer at the start of
    /// the session region. Typed characters are echoed to the serial port (not secrets).
    pub const ASK: u64 = 12;
    /// On stdin: empties the clipboard. `write` on stdin adds to it (at most `CLIPBOARD`
    /// bytes); `read` on stdin with this code | position << 16 reads it from `position`.
    pub const CLIPBOARD: u64 = 13;
    /// On stdin: the clipboard's length.
    pub const CLIPBOARD_LEN: u64 = 14;
    pub const CLIPBOARD_MAX: usize = 64 << 10;
    /// On stdin (ADR-33): a pseudo-terminal. `offset` = the uid its programs run
    /// as (only root may give another uid than its own). Reply: its terminal, for
    /// `SpawnHeader::tty`. The caller holds its master side: it writes what is typed
    /// (`PTY_WRITE`, through the line discipline, Ctrl+C included) and reads what programs
    /// print (`PTY_READ`). It closes with `PTY_CLOSE` or when the caller ends.
    pub const PTY_OPEN: u64 = 15;
    /// `offset` = terminal; the `len` bytes at the start of the session region are typed.
    /// Reply: how many.
    pub const PTY_WRITE: u64 = 16;
    /// `offset` = terminal, `len` = room: what programs printed, at the start of the session
    /// region. Reply: how many (`WouldBlock` if nothing yet).
    pub const PTY_READ: u64 = 17;
    /// `offset` = terminal, `len` = events (`poll::READ`): like `poll::ARM` for the master.
    pub const PTY_ARM: u64 = 18;
    /// `offset` = terminal.
    pub const PTY_CLOSE: u64 = 19;
    /// A pseudo-terminal's output kept for its master, at most (older bytes are dropped).
    pub const PTY_BUFFER: usize = 256 << 10;
    /// Smallest screen `MODE` accepts.
    pub const MIN_WIDTH: u32 = 640;
    pub const MIN_HEIGHT: u32 = 480;
}

/// One process in `init::PS`'s answer.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcInfo {
    pub pid: u64,
    /// RAM charged to the process, in bytes.
    pub ram: u64,
    pub state: u8,
    pub name: [u8; 16],
    pub uid: u32,
    /// Its process index: the client number in servers' badges (`SockInfo::client`).
    pub index: u32,
    /// its parent's pid (0: none).
    pub parent: u64,
}

pub mod state {
    pub const RUNNING: u8 = 0;
    /// Blocked in `init::WAIT`.
    pub const WAITING: u8 = 1;
    /// A system server.
    pub const SERVER: u8 = 2;
}

/// One system service in `init::SVC_LIST`'s answer.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ServiceInfo {
    pub name: [u8; 16],
    /// 0 running, 1 waiting to restart, 2 stopped (too many crashes), 3 not started.
    pub state: u8,
    pub restarts: u32,
    pub pid: u64,
    /// Its memory budget, in KiB.
    pub memory_kib: u32,
}

/// `init::MEMINFO`'s answer, in bytes.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct MemInfo {
    pub total: u64,
    pub free: u64,
    /// what programs may still take (beyond the reserve, ADR-39), and `init`'s free
    /// CSlots (each frame a program maps takes one).
    pub programs_free: u64,
    pub slots_free: u64,
    /// 2 MiB pieces of heaps mapped with 4 KiB pages since boot because no free
    /// 2 MiB block was left (fragmentation).
    pub small_fallbacks: u64,
    /// CSlots holding untyped pieces (free or split). Pieces are merged back only
    /// when free slots run short, so a leak check counts `slots_free + slots_in_pieces`.
    pub slots_in_pieces: u64,
}

/// Page shared by `init` and `ui`: `init`'s log ring (bytes `init` writes and `ui` prints), the
/// foreground process of each terminal, and the processes that ended (bit `i`: process `i`;
/// `ui` forgets their raw mode and pending read). `init` never calls `ui`; it writes here and
/// signals `NOTIFY_LOG`.
#[repr(C)]
pub struct UiPage {
    pub head: core::sync::atomic::AtomicU32,
    pub tail: core::sync::atomic::AtomicU32,
    /// Per terminal: the process index that gets its input; `u32::MAX` = none.
    pub foreground: [core::sync::atomic::AtomicU32; TTYS],
    pub ended: [core::sync::atomic::AtomicU64; 4],
    /// Clients in raw mode (bit `i`: process `i`); here, so it survives a restart of `ui`.
    pub raw: [core::sync::atomic::AtomicU64; 4],
    pub ring: [u8; UI_RING],
}

pub const UI_RING: usize = PAGE - 8 - 4 * TTYS - 32 - 32;
const _: () = assert!(core::mem::size_of::<UiPage>() == PAGE);
/// Where the `UiPage` is mapped in `ui`.
pub const UI_PAGE: usize = 0x40_0000_0000;
/// Where `ui` maps the PL011's registers.
pub const UART: usize = 0x40_0001_0000;
/// Where `devices` maps the PL031's registers.
pub const RTC: usize = 0x40_0001_0000;
/// Where `devices` maps the PL061 GPIO (power button).
pub const GPIO: usize = 0x40_0002_0000;
/// Servers only: the region `init::DMA_ALLOC` maps (one 2 MiB page: physically contiguous).
pub const DMA: usize = 0x50_0000_0000;
pub const DMA_SIZE: usize = 2 << 20;
/// Servers only: device registers mapped by `init::MAP_PCI`, one BAR after another.
pub const MMIO: usize = 0x51_0000_0000;
/// `ui` only: the framebuffer (`init::FRAMEBUFFER`), mapped cacheable.
pub const FRAMEBUFFER: usize = 0x52_0000_0000;
pub const FRAMEBUFFER_MAX: usize = 16 << 20;
/// Where `ui` maps the `fw_cfg` device's registers.
pub const FW_CFG: usize = 0x40_0007_0000;
/// A program's surface memory (`ui::SURFACE`), shared with `ui`.
pub const SURFACE: usize = 0x54_0000_0000;
pub const SURFACE_MAX: usize = 16 << 20;

/// Where a surface of `len` bytes starts, from `SURFACE` (in its program) and from the
/// program's place in `SURFACES` (in `ui`): past 1 MiB it is made of 2 MiB large pages from
/// the second 2 MiB on, so it never needs the page table a small surface left in the first
///. The surface ends within `SURFACE_MAX`.
pub const fn surface_offset(len: usize) -> usize {
    if len > 1 << 20 { 2 << 20 } else { 0 }
}
/// `ui` only: every program's surface memory, `SURFACE_MAX` apart by process index.
pub const SURFACES: usize = 0x60_0000_0000;
/// Where `devices` maps bus 0 of the PCIe configuration space (ECAM, 1 MiB).
pub const ECAM: usize = 0x40_0010_0000;
pub const ECAM_SIZE: usize = 1 << 20;
