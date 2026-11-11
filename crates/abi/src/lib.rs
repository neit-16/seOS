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
/// One read-only page: the arguments, each followed by a NUL byte; the first is the program name.
/// Its length in bytes is passed in `x0`.
pub const ARGS: usize = 0x7f_0012_0000;

/// Shared memory of a process's sessions, on the client side (ADR-9): `read`/`write` name an
/// offset and length in these regions. All three share one 2 MiB page table.
pub const SHM_INIT: usize = 0x20_0000_0000;
pub const SHM_INIT_SIZE: usize = PAGE;
pub const SHM_UI: usize = 0x20_0001_0000;
pub const SHM_UI_SIZE: usize = 64 << 10;
/// Session with the server given to `spawn(.., connect)`.
pub const SHM_CONNECT: usize = 0x20_0002_0000;
pub const SHM_CONNECT_SIZE: usize = 64 << 10;
/// Server side: the session region of client `i` (its process index, from the badge) is at
/// `SESSIONS + i * SESSION_STRIDE`.
pub const SESSIONS: usize = 0x30_0000_0000;
pub const SESSION_STRIDE: usize = 64 << 10;

/// Every process gets a CNode of `2^CNODE_BITS` slots.
pub const CNODE_BITS: usize = 6;
/// Handle to `init` (process services), badged with the process index.
pub const CAP_INIT: usize = 1;
/// The thread's fault endpoint: `init`'s endpoint with `FAULT_BADGE` set.
pub const CAP_FAULT: usize = 2;
pub const CAP_STDIN: usize = 3;
pub const CAP_STDOUT: usize = 4;
pub const CAP_STDERR: usize = 5;
/// Handle to `devices` (time).
pub const CAP_DEVICES: usize = 6;
/// The process's own endpoint: clients connected to it send here (every process can serve).
pub const CAP_SERVE: usize = 7;
/// Handle to the server given to `spawn(.., connect)`.
pub const CAP_CONNECT: usize = 8;
/// Server extras: the IRQ handler, `IRQControl` (for `devices`' timer), and a send cap to the
/// process's bound notification (for registering wake-ups).
pub const CAP_IRQ: usize = 16;
pub const CAP_IRQ_CONTROL: usize = 17;
pub const CAP_NOTIFICATION: usize = 18;
/// A copy of the server's own CNode cap, to save reply caps into it.
pub const CAP_CNODE: usize = 19;
/// `devices` only: seL4's SMC cap, for PSCI power off and reset.
pub const CAP_SMC: usize = 20;
/// Slots for deferred replies (`seL4_CNode_SaveCaller`).
pub const CAP_REPLY_FIRST: usize = 32;
pub const CAP_REPLY_COUNT: usize = 32;

/// Badge bit of `CAP_FAULT`: tells `init` a message is a fault, not a request.
pub const FAULT_BADGE: u64 = 1 << 62;
/// Badge bit of signals on a server's bound notification; never set on endpoint badges.
pub const NOTIFY_BADGE: u64 = 1 << 63;
pub const NOTIFY_IRQ: u64 = 1;
pub const NOTIFY_LOG: u64 = 2;
pub const NOTIFY_TIMER: u64 = 4;

/// `control` codes of `init` (the `handle` word of the request).
pub mod init {
    /// Arguments (NUL-separated, program name first) in the session region at `offset`/`len`.
    /// Reply: the PID.
    pub const SPAWN: u64 = 1;
    /// `offset` = PID. Reply when it ends: its exit code, or `KILLED` after a fault.
    pub const WAIT: u64 = 2;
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
    /// The program names, NUL-separated, into the session page. Reply: their total length.
    pub const PROGRAMS: u64 = 9;
    /// From `ui` only: Ctrl+C was typed; ends the foreground program (never the shell).
    pub const INTERRUPT: u64 = 10;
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
}

/// `control` codes of `ui` (on the stdin handle).
pub mod ui {
    /// `offset` = 1: raw input (no echo, no line editing, every byte delivered, Ctrl+C included);
    /// 0: lines (the default).
    pub const RAW: u64 = 1;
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
}

pub mod state {
    pub const RUNNING: u8 = 0;
    /// Blocked in `init::WAIT`.
    pub const WAITING: u8 = 1;
    /// A system server.
    pub const SERVER: u8 = 2;
}

/// `init::MEMINFO`'s answer, in bytes.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct MemInfo {
    pub total: u64,
    pub free: u64,
}

/// Page shared by `init` and `ui`: `init`'s log ring (bytes `init` writes and `ui` prints) and
/// the foreground process. `init` never calls `ui`; it writes here and signals `NOTIFY_LOG`.
#[repr(C)]
pub struct UiPage {
    /// Process index that gets console input; `u32::MAX` = none.
    pub foreground: core::sync::atomic::AtomicU32,
    pub head: core::sync::atomic::AtomicU32,
    pub tail: core::sync::atomic::AtomicU32,
    pub ring: [u8; UI_RING],
}

pub const UI_RING: usize = PAGE - 12;
/// Where the `UiPage` is mapped in `ui`.
pub const UI_PAGE: usize = 0x40_0000_0000;
/// Where `ui` maps the PL011's registers.
pub const UART: usize = 0x40_0001_0000;
/// Where `devices` maps the PL031's registers.
pub const RTC: usize = 0x40_0001_0000;
/// Where `devices` maps the PL061 GPIO (power button).
pub const GPIO: usize = 0x40_0002_0000;
