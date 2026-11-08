//! The contract between `init` and the programs it starts: process memory layout,
//! the caps every process gets, and the requests it can send to `init`.
//! Documented in docs/architecture/process-layout.md; earlier replaces the requests with the
//! handle protocol.
#![no_std]

pub const PAGE: usize = 4096;

/// The heap grows up from here, one `GROW` request at a time.
pub const HEAP_BASE: usize = 0x10_0000_0000;
/// Initial stack pointer. The stack is the `STACK_SIZE` bytes below; the page under it stays
/// unmapped as a guard. Stack, IPC buffer and arguments share one last-level page table.
pub const STACK_TOP: usize = 0x7f_0010_0000;
pub const STACK_SIZE: usize = 64 << 10;
pub const IPC_BUFFER: usize = 0x7f_0011_0000;
/// One read-only page: the arguments, each followed by a NUL byte; the first is the program name.
/// Its length in bytes is passed in `x0`.
pub const ARGS: usize = 0x7f_0012_0000;

/// Every process gets a CNode of `2^CNODE_BITS` slots.
pub const CNODE_BITS: usize = 4;
/// Endpoint to `init`, badged with the PID. Also the fault endpoint.
pub const CAP_INIT: usize = 1;
/// Caps passed by `spawn(.., handles)` start here.
pub const CAP_HANDLES: usize = 2;
pub const MAX_HANDLES: usize = (1 << CNODE_BITS) - CAP_HANDLES;

/// Request labels. seL4 fault messages use the kernel's fault labels, which are all smaller.
/// `EXIT`: MR0 = exit code. No reply.
pub const EXIT: u64 = 0x100;
/// `GROW`: MR0 = bytes to add to the heap. Reply MR0 = start of the new memory, 0 = out of memory.
pub const GROW: u64 = 0x101;
/// `PAUSE`: never answered; the caller blocks until it is killed (tests).
pub const PAUSE: u64 = 0x102;
