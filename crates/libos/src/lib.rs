//! `libos`: the runtime of every program `init` starts (ADR-4). A small, `std`-like API on top of
//! the handle protocol (`ipc`, ADR-9): console, heap, processes and time. Programs never touch
//! seL4 directly; servers use `sys` and `crates/server`.
//!
//! Public API (budget 80 for the first release): see `docs/app-dev/getting-started.md`.
#![no_std]

extern crate alloc;

pub mod fs;
mod heap;
mod process;
pub mod stdio;

pub use process::{
    Args, Command, Ids, Stdio, absolute, cwd, ids, set_cwd, spawn, var, vars, which,
};
pub use stdio::{read_line, read_stdin, set_raw, terminal_size, write_stdout};

use core::time::Duration;

pub use abi;
pub use sel4_sys as sys;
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
    /// Not a program (no ELF image, or a `#!` stub pointing at another stub).
    NotExecutable,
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
    pub fn call(self, op: ipc::Op, word: u64, offset: u64, len: u64) -> Result<u64> {
        let (label, [w0, w1, w2]) = ipc::Request {
            op,
            handle: word,
            offset,
            len,
        }
        .encode();
        let (mut m0, mut m1, mut m2, mut m3) = (w0, w1, w2, 0);
        let info = sel4_sys::seL4_CallWithMRsWithoutIPCBuffer(
            self.0,
            seL4_MessageInfo::new(label, 0, 0, 3),
            Some(&mut m0),
            Some(&mut m1),
            Some(&mut m2),
            Some(&mut m3),
        );
        ipc::Response::decode(info.get_label(), [m0])
            .result()
            .map_err(Error::from)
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

fn devices() -> Handle {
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

/// The processes, into `out`; returns how many were written.
pub fn ps(out: &mut [abi::ProcInfo]) -> Result<usize> {
    let n = init().control(abi::init::PS, 0)? as usize;
    let records = init_shm().as_ptr().cast::<abi::ProcInfo>();
    for (i, slot) in out.iter_mut().take(n).enumerate() {
        // SAFETY: init wrote `n` records into the page; read unaligned, they are plain data.
        *slot = unsafe { records.add(i).read_unaligned() };
    }
    Ok(n.min(out.len()))
}

/// The system services (`init`'s service manager), into `out`; returns how many were written.
pub fn services(out: &mut [abi::ServiceInfo]) -> Result<usize> {
    let n = init().control(abi::init::SVC_LIST, 0)? as usize;
    let records = init_shm().as_ptr().cast::<abi::ServiceInfo>();
    for (i, slot) in out.iter_mut().take(n).enumerate() {
        // SAFETY: init wrote `n` records into the page; read unaligned, they are plain data.
        *slot = unsafe { records.add(i).read_unaligned() };
    }
    Ok(n.min(out.len()))
}

/// Root only: ends system service `index` (of [`services`]) and starts it again.
pub fn restart_service(index: usize) -> Result<()> {
    init()
        .control(abi::init::SVC_RESTART, index as u64)
        .map(drop)
}

/// Total and free RAM.
pub fn meminfo() -> Result<abi::MemInfo> {
    init().control(abi::init::MEMINFO, 0)?;
    // SAFETY: init wrote a MemInfo at the start of the page.
    Ok(unsafe { init_shm().as_ptr().cast::<abi::MemInfo>().read_unaligned() })
}

/// The PCI functions on bus 0, as `devices` found them.
pub fn pci_devices(out: &mut [abi::PciInfo]) -> Result<usize> {
    let n = devices().control(abi::devices::PCI_COUNT, 0)? as usize;
    for (i, info) in out.iter_mut().take(n).enumerate() {
        let get =
            |f: u64| devices().control(abi::devices::PCI_INFO, i as u64 * abi::pci::FIELDS + f);
        let id = get(abi::pci::FIELD_ID)?;
        *info = abi::PciInfo {
            bdf: id as u16,
            vendor: (id >> 16) as u16,
            device: (id >> 32) as u16,
            irq: (id >> 48) as u16,
            class: get(abi::pci::FIELD_CLASS)? as u32,
            ..abi::PciInfo::default()
        };
        for k in 0..6 {
            info.bar[k] = get(abi::pci::FIELD_BAR + k as u64)?;
            info.bar_len[k] = get(abi::pci::FIELD_BAR_LEN + k as u64)?;
        }
    }
    Ok(n.min(out.len()))
}

/// Servers only: maps BAR `bar` of PCI function `bdf` (bus 0) into this process and
/// returns the address of its registers.
pub fn map_pci(bdf: u16, bar: u8) -> Result<usize> {
    init()
        .control(abi::init::MAP_PCI, bdf as u64 | (bar as u64) << 8)
        .map(|v| v as usize)
}

/// Servers only: takes the IRQ handler of GIC interrupt `spi` (a PCIe INTx line) into
/// `CAP_IRQ`; it signals this process's notification with `NOTIFY_IRQ`.
pub fn pci_irq(spi: u16) -> Result<()> {
    init().control(abi::init::PCI_IRQ, spi as u64).map(drop)
}

/// Servers only: `len` bytes of physically contiguous RAM, mapped at `abi::DMA`; returns the
/// physical address.
pub fn dma_alloc(len: usize) -> Result<u64> {
    init().control(abi::init::DMA_ALLOC, len as u64)
}

/// Powers the machine off, after writing cached file data to the disk. Returns only if that
/// failed.
pub fn shutdown() -> Error {
    let _ = fs::sync();
    devices()
        .control(abi::devices::SHUTDOWN, 0)
        .err()
        .unwrap_or(Error::NotPermitted)
}

/// Resets the machine. Returns only if that failed.
pub fn reboot() -> Error {
    let _ = fs::sync();
    devices()
        .control(abi::devices::REBOOT, 0)
        .err()
        .unwrap_or(Error::NotPermitted)
}

/// Waits for `pid` to end and returns its exit code (`abi::init::KILLED` after a fault).
pub fn wait(pid: Pid) -> Result<i64> {
    init().control(abi::init::WAIT, pid).map(|c| c as i64)
}

pub fn kill(pid: Pid) -> Result<()> {
    init().control(abi::init::KILL, pid).map(drop)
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
