//! `init`'s output (kernel printing is off: `ui` owns the PL011). Until `ui` runs, `init`
//! writes to the UART itself; then it appends to the log ring it shares with `ui` and signals
//! it, never blocking on `ui`. A panic always goes straight to the UART, so it is never lost.

use core::fmt::{self, Write};
use core::sync::atomic::{AtomicU64, Ordering};

use pl011::Pl011;
use resource::Slot;
use sel4::FrameObjectType;

use crate::res::{self, ROOT};
use crate::vspace::{self, Rights};

/// Where `init` maps the PL011.
const UART: usize = 0x63_0000_0000;

/// The UART frame's slot (0: not mapped yet), the shared `UiPage`'s address and the signal cap
/// to `ui` (0: still writing to the UART). Atomics, so a panic while printing cannot deadlock.
static UART_FRAME: AtomicU64 = AtomicU64::new(0);
static RING: AtomicU64 = AtomicU64::new(0);
static SIGNAL: AtomicU64 = AtomicU64::new(0);
/// Bytes dropped because the ring was full (ui could not keep up).
static DROPPED: AtomicU64 = AtomicU64::new(0);
/// The system log's `LogRing` (0: none yet) and the signal cap to `fs` (0: not running).
static LOG: AtomicU64 = AtomicU64::new(0);
static LOG_SIGNAL: AtomicU64 = AtomicU64::new(0);

/// Maps the UART for early output and installs the logger and the panic hook.
pub fn init(dtb: &fdt::Fdt) {
    let uart = crate::dtb::device(dtb, "arm,pl011").expect("no PL011 in DTB");
    let frame = res::with(|r| -> Result<Slot, resource::Error> {
        let f = r.alloc_device(ROOT, FrameObjectType::GRANULE.blueprint(), uart.paddr)?;
        let vspace = sel4::init_thread::slot::VSPACE.cap();
        vspace::map(r, ROOT, vspace, f, UART, Rights::Device)?;
        Ok(f)
    })
    .expect("map UART");
    // SAFETY: just mapped at UART; a VM without a serial port has no PL011 there.
    if unsafe { Pl011::new(UART) }.probe() {
        UART_FRAME.store(frame as u64, Ordering::Release);
    } else {
        // VirtualBox with its serial port off: the RTC (a PL031, PeriphID0 0x31) is there now.
        // SAFETY: as above; an ID register, read-only.
        let id = unsafe { core::ptr::read_volatile((UART + 0xfe0) as *const u32) } & 0xff;
        if id == 0x31 {
            crate::dtb::set_no_uart();
        }
        res::with(|r| r.free(frame)).expect("free the UART frame");
    }
    log::set_logger(&Logger).expect("logger already set");
    log::set_max_level(log::LevelFilter::Info);
    sel4_root_task::panicking::set_hook(&|info| {
        let _ = writeln!(Uart, "{info}");
    });
}

/// The UART's frame cap, for `ui`.
pub fn uart_frame() -> Slot {
    UART_FRAME.load(Ordering::Acquire) as Slot
}

/// From now on, output goes to `ui` through the shared page at `page`, signalled with `signal`.
pub fn hand_over(page: usize, signal: Slot) {
    RING.store(page as u64, Ordering::Release);
    SIGNAL.store(signal as u64, Ordering::Release);
}

/// Log records also go to the system log ring at `ring` from now on.
pub fn set_log(ring: usize) {
    LOG.store(ring as u64, Ordering::Release);
}

/// `fs` is signalled through `signal` when records were added; 0 while `fs` is not running.
pub fn set_log_signal(signal: Slot) {
    LOG_SIGNAL.store(signal as u64, Ordering::Release);
}

/// Appends one record to the system log: `[uptime] LEVEL target: message`. A record that does
/// not fit is dropped whole (`fs` is not draining).
fn system_log(record: &log::Record) {
    let ring = LOG.load(Ordering::Acquire) as usize;
    if ring == 0 {
        return;
    }
    // SAFETY: `set_log` got the address of the LogRing mapped in init.
    let ring = unsafe { &*(ring as *const abi::LogRing) };
    let ms = crate::counter() / (crate::counter_hz() / 1000).max(1);
    let line = alloc::format!(
        "[{:>6}.{:03}] {} {}: {}\n",
        ms / 1000,
        ms % 1000,
        record.level(),
        record.target(),
        record.args()
    );
    let head = ring.head.load(Ordering::Relaxed);
    let tail = ring.tail.load(Ordering::Acquire);
    if head - tail + line.len() as u64 > abi::LOG_RING as u64 {
        return;
    }
    for (i, &b) in line.as_bytes().iter().enumerate() {
        // SAFETY: only init writes the ring's free part; fs reads up to `head`.
        let slot = &ring.data[(head + i as u64) as usize % abi::LOG_RING] as *const u8 as *mut u8;
        unsafe { slot.write_volatile(b) };
    }
    ring.head.store(head + line.len() as u64, Ordering::Release);
    let signal = LOG_SIGNAL.load(Ordering::Acquire) as Slot;
    if signal != 0 {
        crate::kernel::cap::<sel4::cap_type::Notification>(signal).signal();
    }
}

#[cfg(feature = "selftest")]
pub fn dropped() -> u64 {
    DROPPED.load(Ordering::Relaxed)
}

/// Direct UART output: before `ui` runs, and for panics.
struct Uart;

impl Write for Uart {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if UART_FRAME.load(Ordering::Acquire) != 0 {
            // SAFETY: mapped in `init`; ui only drives it once init has handed over (panics
            // excepted, where mixing a line is acceptable).
            let uart = unsafe { Pl011::new(UART) };
            s.bytes().for_each(|b| uart.put(b));
        }
        Ok(())
    }
}

/// Output into `ui`'s log ring.
struct Ring(&'static abi::UiPage);

impl Write for Ring {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let page = self.0;
        let mut head = page.head.load(Ordering::Relaxed);
        let tail = page.tail.load(Ordering::Acquire);
        for &b in s.as_bytes() {
            if head.wrapping_sub(tail) as usize >= abi::UI_RING {
                DROPPED.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            // SAFETY: only init writes the ring's free part; ui reads up to `head`.
            let slot = &page.ring[head as usize % abi::UI_RING] as *const u8 as *mut u8;
            unsafe { slot.write_volatile(b) };
            head = head.wrapping_add(1);
        }
        page.head.store(head, Ordering::Release);
        Ok(())
    }
}

/// Prints `args` and a newline: to `ui` once it runs, else to the UART.
pub fn println(args: fmt::Arguments) {
    let ring = RING.load(Ordering::Acquire) as usize;
    if ring == 0 {
        let _ = writeln!(Uart, "{args}");
        return;
    }
    // SAFETY: `hand_over` got the address of the UiPage mapped in init.
    let page = unsafe { &*(ring as *const abi::UiPage) };
    let _ = writeln!(Ring(page), "{args}");
    let signal = SIGNAL.load(Ordering::Acquire) as Slot;
    crate::kernel::cap::<sel4::cap_type::Notification>(signal).signal();
}

/// `println!` for `init`.
#[macro_export]
macro_rules! out {
    ($($arg:tt)*) => { $crate::console::println(format_args!($($arg)*)) };
}

struct Logger;

impl log::Log for Logger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::max_level()
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            println(format_args!(
                "[{:<5} {}] {}",
                record.level(),
                record.target(),
                record.args()
            ));
            system_log(record);
        }
    }

    fn flush(&self) {}
}
