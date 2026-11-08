//! Runtime for programs started by `init`: entry point, arguments, console output,
//! exit, heap growth and panics. Register-only seL4 calls, so no TLS is needed. `libos`
//! replaces it.
#![no_std]

use core::fmt::{self, Write};

pub use abi;
pub use sel4_sys as sys;
use sel4_sys::{seL4_MessageInfo, seL4_Word};

/// Defines the program's entry point: `rt::entry!(main);` with `fn main(args: rt::Args) -> i64`.
#[macro_export]
macro_rules! entry {
    ($main:path) => {
        #[unsafe(no_mangle)]
        fn rt_main(args: $crate::Args) -> i64 {
            $main(args)
        }
    };
}

unsafe extern "Rust" {
    fn rt_main(args: Args) -> i64;
}

/// `init` starts the process here with `sp = STACK_TOP` and `x0` = length of the arguments page.
#[unsafe(no_mangle)]
extern "C" fn _start(args_len: usize) -> ! {
    let len = args_len.min(abi::PAGE);
    // SAFETY: init maps the read-only arguments page at ARGS before starting the process.
    let bytes = unsafe { core::slice::from_raw_parts(abi::ARGS as *const u8, len) };
    // SAFETY: rt_main is defined by `entry!` in the program.
    let code = unsafe { rt_main(Args { bytes }) };
    exit(code)
}

/// The arguments: the first is the program name.
#[derive(Clone, Copy)]
pub struct Args {
    bytes: &'static [u8],
}

impl Args {
    pub fn iter(self) -> impl Iterator<Item = &'static str> {
        self.bytes
            .split(|&b| b == 0)
            .filter(|a| !a.is_empty())
            .map(|a| core::str::from_utf8(a).unwrap_or("?"))
    }

    pub fn get(self, i: usize) -> Option<&'static str> {
        self.iter().nth(i)
    }
}

fn info(label: u64, length: u64) -> seL4_MessageInfo {
    seL4_MessageInfo::new(label, 0, 0, length)
}

pub fn exit(code: i64) -> ! {
    let init = abi::CAP_INIT as seL4_Word;
    sel4_sys::seL4_SendWithMRsWithoutIPCBuffer(
        init,
        info(abi::EXIT, 1),
        Some(code as seL4_Word),
        None,
        None,
        None,
    );
    unreachable!("init does not resume an exited process")
}

/// Adds at least `bytes` to the heap; `None` when the process is out of memory.
pub fn grow(bytes: usize) -> Option<*mut u8> {
    let mut mr0 = bytes as seL4_Word;
    let init = abi::CAP_INIT as seL4_Word;
    sel4_sys::seL4_CallWithMRsWithoutIPCBuffer(
        init,
        info(abi::GROW, 1),
        Some(&mut mr0),
        None,
        None,
        None,
    );
    (mr0 != 0).then_some(mr0 as *mut u8)
}

/// Blocks until `init` kills the process.
pub fn pause() -> ! {
    let init = abi::CAP_INIT as seL4_Word;
    sel4_sys::seL4_CallWithMRsWithoutIPCBuffer(init, info(abi::PAUSE, 0), None, None, None, None);
    unreachable!("init never answers PAUSE")
}

/// The IPC buffer `init` maps at `IPC_BUFFER`, for calls that need more than registers.
pub fn ipc_buffer() -> &'static mut sel4_sys::seL4_IPCBuffer {
    // SAFETY: init maps one IPC buffer page per process there; processes are single-threaded.
    unsafe { &mut *(abi::IPC_BUFFER as *mut sel4_sys::seL4_IPCBuffer) }
}

/// Virtual counter ticks (`KernelArmExportVCNTUser`) and their frequency.
pub fn counter() -> u64 {
    let ticks: u64;
    // SAFETY: reads a counter register that the kernel lets EL0 read.
    unsafe { core::arch::asm!("mrs {}, cntvct_el0", out(reg) ticks) };
    ticks
}

pub fn counter_hz() -> u64 {
    let hz: u64;
    // SAFETY: CNTFRQ_EL0 is readable from EL0 whenever the counter is.
    unsafe { core::arch::asm!("mrs {}, cntfrq_el0", out(reg) hz) };
    hz
}

pub struct Console;

impl Write for Console {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        s.bytes().for_each(sel4_sys::seL4_DebugPutChar);
        Ok(())
    }
}

#[macro_export]
macro_rules! println {
    ($($arg:tt)*) => {{
        use core::fmt::Write as _;
        let _ = writeln!($crate::Console, $($arg)*);
    }};
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    let _ = writeln!(Console, "{info}");
    exit(101)
}
