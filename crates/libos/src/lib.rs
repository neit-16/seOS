//! `libos`: the runtime of every program `init` starts (ADR-4). A small, `std`-like API on top of
//! the handle protocol (`ipc`, ADR-9): console, heap, processes and time. Programs never touch
//! seL4 directly; servers use `sys` and `crates/server`.
//!
//! Public API (budget 80 for the first release): see `docs/app-dev/getting-started.md`.
#![no_std]

extern crate alloc;

pub mod dma;
pub mod fs;
pub mod gfx;
mod heap;
pub use heap::prefer_large_pages;
pub mod net;
pub mod poll;
mod process;
pub mod pty;
pub mod stdio;
pub mod sys;
pub mod usb;

pub use poll::{PollFd, Source, poll};
pub use process::{
    Args, Command, Ids, Stdio, absolute, cwd, ids, set_cwd, spawn, var, vars, which,
};
pub use stdio::{read_line, read_stdin, set_raw, stdin, terminal_size, write_stdout};

use core::time::Duration;

pub use abi;
/// Raw seL4 system calls (servers and drivers).
pub use sel4_sys as sel4;
use sel4_sys::{seL4_MessageInfo, seL4_Word};

/// Process identifier, unique for the life of the system.
pub type Pid = u64;

/// Errors from the system services.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    BadRequest,
    BadHandle,
    NotPermitted,
    NotFound,
    WouldBlock,
    Closed,
    TooLarge,
    NoMemory,
    Exists,
    NotDir,
    IsDir,
    NotEmpty,
    NoSpace,
    /// A network operation took longer than its timeout.
    TimedOut,
    /// The peer refused the connection.
    Refused,
    /// Not a program (no ELF image, or a `#!` stub pointing at another stub).
    NotExecutable,
    /// A symbolic link on the way, or opened: `fs` follows none (ADR-41).
    Loop,
    /// A USB endpoint stalled: `usb::clear_halt` before using it again.
    Stalled,
}

impl From<ipc::Status> for Error {
    fn from(s: ipc::Status) -> Self {
        use ipc::Status::*;
        match s {
            BadHandle => Error::BadHandle,
            NotPermitted => Error::NotPermitted,
            NotFound => Error::NotFound,
            WouldBlock => Error::WouldBlock,
            Closed => Error::Closed,
            TooLarge => Error::TooLarge,
            NoMemory => Error::NoMemory,
            Exists => Error::Exists,
            NotDir => Error::NotDir,
            IsDir => Error::IsDir,
            NotEmpty => Error::NotEmpty,
            NoSpace => Error::NoSpace,
            TimedOut => Error::TimedOut,
            Refused => Error::Refused,
            Loop => Error::Loop,
            Stalled => Error::Stalled,
            // `Handle::call` asks again; any other path sees a request that would wait.
            Pending => Error::WouldBlock,
            Ok | BadRequest => Error::BadRequest,
        }
    }
}

pub type Result<T> = core::result::Result<T, Error>;

/// An open resource: an endpoint cap to the server that owns it (ADR-9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Handle(seL4_Word);

impl Handle {
    pub const fn from_slot(slot: usize) -> Handle {
        Handle(slot as seL4_Word)
    }

    /// One request round trip: label + 3 words, reply label + 1 word; registers only (ADR-13).
    /// `Pending` (ADR-50: a passive server keeps no caller waiting): wait for the ready
    /// notification, then the same request again.
    pub fn call(self, op: ipc::Op, word: u64, offset: u64, len: u64) -> Result<u64> {
        let (label, [w0, w1, w2]) = ipc::Request {
            op,
            handle: word,
            offset,
            len,
        }
        .encode();
        loop {
            let (mut m0, mut m1, mut m2, mut m3) = (w0, w1, w2, 0);
            let info = sel4_sys::seL4_CallWithMRsWithoutIPCBuffer(
                self.0,
                seL4_MessageInfo::new(label, 0, 0, 3),
                Some(&mut m0),
                Some(&mut m1),
                Some(&mut m2),
                Some(&mut m3),
            );
            let r = ipc::Response::decode(info.get_label(), [m0]);
            if r.status != ipc::Status::Pending {
                return r.result().map_err(Error::from);
            }
            poll::wait_ready();
        }
    }

    pub fn read(self, offset: usize, len: usize) -> Result<usize> {
        self.call(ipc::Op::Read, 0, offset as u64, len as u64)
            .map(|n| n as usize)
    }

    pub fn write(self, offset: usize, len: usize) -> Result<usize> {
        self.call(ipc::Op::Write, 0, offset as u64, len as u64)
            .map(|n| n as usize)
    }

    pub fn control(self, code: u64, arg: u64) -> Result<u64> {
        self.call(ipc::Op::Control, code, arg, 0)
    }
}

pub(crate) fn init() -> Handle {
    Handle::from_slot(abi::CAP_INIT)
}

pub(crate) fn devices() -> Handle {
    Handle::from_slot(abi::CAP_DEVICES)
}

/// The region shared with the server given to `spawn(.., connect)`.
pub fn connect_shm() -> &'static mut [u8] {
    // SAFETY: as above, for SHM_CONNECT; empty mapping only if the program was not connected.
    unsafe { core::slice::from_raw_parts_mut(abi::SHM_CONNECT as *mut u8, abi::SHM_CONNECT_SIZE) }
}

/// The handle to the server given to `spawn(.., connect)`.
pub fn connected() -> Handle {
    Handle::from_slot(abi::CAP_CONNECT)
}

/// The init session page (requests with data in or out).
pub(crate) fn init_shm() -> &'static mut [u8] {
    // SAFETY: init maps SHM_INIT_SIZE bytes there for every program; programs are single-threaded.
    unsafe { core::slice::from_raw_parts_mut(abi::SHM_INIT as *mut u8, abi::SHM_INIT_SIZE) }
}

/// Waits for `pid` to end and returns its exit code (`abi::init::KILLED` after a fault).
pub fn wait(pid: Pid) -> Result<i64> {
    init().control(abi::init::WAIT, pid).map(|c| c as i64)
}

/// Waits for any child of this program to end; its PID (`wait(pid)` then gives its code).
/// `NotFound` when it has no child.
pub fn wait_any() -> Result<Pid> {
    init().control(abi::init::WAIT, abi::init::ANY_CHILD)
}

/// `wait_any`, giving up with `TimedOut` after `timeout` (at least 1 µs).
pub fn wait_any_for(timeout: Duration) -> Result<Pid> {
    let us = (timeout.as_micros() as u64).max(1);
    init().call(ipc::Op::Control, abi::init::WAIT, abi::init::ANY_CHILD, us)
}

pub fn getpid() -> Pid {
    init().control(abi::init::GETPID, 0).unwrap_or(0)
}

pub fn exit(code: i64) -> ! {
    let _ = init().control(abi::init::EXIT, code as u64);
    unreachable!("init does not resume an exited program")
}

/// Time since boot, from the counter every program may read (no IPC).
pub fn now() -> Duration {
    let (ticks, hz): (u64, u64);
    // SAFETY: the kernel lets EL0 read the virtual counter and its frequency (KernelArmExportVCNTUser).
    unsafe {
        core::arch::asm!("mrs {}, cntvct_el0", out(reg) ticks);
        core::arch::asm!("mrs {}, cntfrq_el0", out(reg) hz);
    }
    Duration::from_nanos((ticks as u128 * 1_000_000_000 / hz as u128) as u64)
}

/// The step of `now` (one tick of the counter), at least 1 ns (WASI
/// `clock_res_get`).
pub fn clock_resolution() -> Duration {
    let hz: u64;
    // SAFETY: as in `now`.
    unsafe { core::arch::asm!("mrs {}, cntfrq_el0", out(reg) hz) };
    Duration::from_nanos(1_000_000_000u64.div_ceil(hz.max(1)).max(1))
}

/// Gives the CPU to another program of the same priority, if one is ready (WASI
/// `sched_yield`).
pub fn yield_now() {
    sel4_sys::seL4_Yield();
}

/// Blocks for at least `d` (one-shot timer in `devices`, no polling).
pub fn sleep(d: Duration) -> Result<()> {
    devices()
        .control(abi::devices::SLEEP, d.as_micros() as u64)
        .map(drop)
}

/// Fills `buf` with random bytes (`devices`' generator: entropy mixed with SHA-256, ChaCha20).
pub fn random(buf: &mut [u8]) -> Result<()> {
    for chunk in buf.chunks_mut(8) {
        let v = devices().control(abi::devices::RANDOM, 0)?.to_le_bytes();
        chunk.copy_from_slice(&v[..chunk.len()]);
    }
    Ok(())
}

/// Seconds since the Unix epoch, from the real-time clock.
pub fn wall_clock() -> Result<u64> {
    devices().control(abi::devices::WALL_CLOCK, 0)
}

/// Adds at least `bytes` to the heap; used by the allocator, and by programs that manage memory
/// themselves.
pub fn grow(bytes: usize) -> Result<*mut u8> {
    init()
        .control(abi::init::GROW, bytes as u64)
        .map(|a| a as *mut u8)
}

/// Gives the heap above `end` back to `init` (`heap.rs`).
pub(crate) fn shrink(end: usize) -> Result<()> {
    init().control(abi::init::SHRINK, end as u64).map(drop)
}

/// Runs this process `steps` below its priority from now on; never back up.
pub fn nice(steps: u8) -> Result<()> {
    init().control(abi::init::NICE, steps as u64).map(drop)
}

/// Memory needed only for a moment: fresh zeroed pages at `abi::SCRATCH`, given
/// back to the pool when dropped. One at a time per program.
pub struct Scratch {
    len: usize,
}

static SCRATCH_TAKEN: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

impl Scratch {
    pub fn new(len: usize) -> Result<Scratch> {
        use core::sync::atomic::Ordering;
        if len == 0 || SCRATCH_TAKEN.swap(true, Ordering::Acquire) {
            return Err(Error::WouldBlock); // one scratch at a time
        }
        match init().control(abi::init::SCRATCH, len as u64) {
            Ok(_) => Ok(Scratch { len }),
            Err(e) => {
                SCRATCH_TAKEN.store(false, Ordering::Release);
                Err(e)
            }
        }
    }

    pub fn bytes(&mut self) -> &mut [u8] {
        // SAFETY: init mapped `len` bytes at SCRATCH for this program; only this value (one at a
        // time) hands them out, for as long as it lives.
        unsafe { core::slice::from_raw_parts_mut(abi::SCRATCH as *mut u8, self.len) }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = init().control(abi::init::SCRATCH, 0);
        SCRATCH_TAKEN.store(false, core::sync::atomic::Ordering::Release);
    }
}

/// ADR-42: fresh zeroed, read-write memory at `abi::CODE` (`len` bytes, rounded
/// up to pages), replacing this program's code region. Fill it with an `.aot` file, then
/// `seal_code`.
pub fn code_region(len: usize) -> Result<&'static mut [u8]> {
    init().control(abi::init::CODE, len as u64)?;
    // SAFETY: init mapped `len` bytes there for this program, until the next `code_region`.
    Ok(unsafe { core::slice::from_raw_parts_mut(abi::CODE as *mut u8, len) })
}

/// Asks `init` to check the code region's signature and make it read-only and executable for
/// good. Returns the compiled module's length (it starts at `abi::CODE + aotfile::HEADER`).
/// After this, the region must not be written (doing so is a fault).
pub fn seal_code() -> Result<usize> {
    init().control(abi::init::CODE_SEAL, 0).map(|n| n as usize)
}

/// Defines the program's entry point: `libos::entry!(main);` with `fn main(args: libos::Args) -> i64`.
#[macro_export]
macro_rules! entry {
    ($main:path) => {
        #[unsafe(no_mangle)]
        fn libos_main(args: $crate::Args) -> i64 {
            $main(args)
        }
    };
}

unsafe extern "Rust" {
    fn libos_main(args: Args) -> i64;
}

/// `init` starts the program here with `sp = STACK_TOP` and `x0` = length of the arguments page.
#[unsafe(no_mangle)]
extern "C" fn _start(args_len: usize) -> ! {
    let len = args_len.min(abi::PAGE);
    // SAFETY: init maps the read-only arguments page at ARGS before starting the program.
    let bytes = unsafe { core::slice::from_raw_parts(abi::ARGS as *const u8, len) };
    let args = process::start(bytes);
    // SAFETY: libos_main is defined by `entry!` in the program.
    let code = unsafe { libos_main(args) };
    exit(code)
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    eprintln!("{info}");
    exit(101)
}
