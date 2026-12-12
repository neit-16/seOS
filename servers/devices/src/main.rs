//! `devices`: time and power. `sleep` requests wait in one queue and the earliest deadline is
//! armed on `devices`' timer thread (MCS, ADR-47): one wake-up at a time, no periodic tick. Wall-clock time comes from the PL031 RTC, read once at start
//! and then advanced with the counter. Power off and reset go to the firmware (PSCI) through
//! seL4's SMC cap (patch 6, ADR-20); the power button is a PL061 GPIO pin.
#![no_std]
#![no_main]

mod pci;
mod random;
mod rng;
mod watchdog;

use core::sync::atomic::{AtomicU64, Ordering};

use abi::{NOTIFY_IRQ, NOTIFY_TIMER};
use libos::sel4::{seL4_ARM_SMCContext, seL4_IPCBuffer, seL4_Word};
use server::{Ctx, Handler, Op, Reply, Request, Response, Status, Token};

libos::entry!(main);

/// `SLEEP` callers (at most one per reply slot), alarms, and programs' `READY_AT` deadlines.
const SLEEPERS: usize = abi::CAP_REPLY_COUNT + 96;
/// reply objects a program's `SLEEP` never takes, kept for services and daemons.
/// Past the rest, a program sleeps through `Pending` (`asleep`).
const RESERVED_REPLIES: u32 = 8;

struct Devices {
    /// The power button's GPIO pin, if the DTB names one.
    power_pin: Option<u32>,
    /// PCI functions on bus 0, if the DTB has a PCIe host bridge.
    pci: Option<pci::Pci>,
    random: random::Random,
    /// ADR-60: the hardware watchdog, if the machine has one.
    watchdog: Option<watchdog::Watchdog>,
    /// Test builds (`selftest`): `WATCHDOG` 1 stops the software watchdog (`wdtest hw`).
    test: bool,
    /// `svcmgr` fed the watchdogs at least once (`WATCHDOG` 2).
    fed: bool,
    hz: u64,
    /// A slew in progress (`ADJUST_WALL_CLOCK`): its total (µs) and when it started (ticks).
    slew: Option<(i64, u64)>,
    /// Deadlines and who to wake.
    sleepers: [Option<(u64, Wake)>; SLEEPERS],
    /// per client, a `SLEEP` answered `Pending`: its deadline (ticks; 0: none) and
    /// the microseconds asked, to know the same request asked again (`libos::Handle::call`).
    asleep: [(u64, u64); 256],
    timer: usertimer::Timer,
    /// The target the timer thread has, until it fires.
    armed: Option<u64>,
    /// The most a sleeper was woken after its deadline (ticks; `TIMER_LATE`).
    late: u64,
    /// The PL031's alarm, the timer's backup, when `init` gave its interrupt (`rtc-alarm`).
    backup: Option<Backup>,
    /// How often the backup found the timer over a second late (`TIMER_RESCUES`).
    rescues: u64,
}

/// QEMU on Hypervisor.framework can miss the kernel's timer
/// interrupt while the guest idles (the timer thread woke 116 s late; any other interrupt
/// freed it). The PL031's alarm is QEMU's own timer: armed 1–3 s after the target, its
/// interrupt enters the kernel, which then releases the timer thread; if the thread still has
/// not fired, `devices` arms it again, which runs it at once.
struct Backup {
    /// RTC seconds at counter 0, as last measured.
    base: u64,
    /// The match register as last written; `None`: the alarm is masked.
    set: Option<u64>,
}

// PL031 registers.
const RTC_DR: usize = 0x00;
const RTC_MR: usize = 0x04;
const RTC_IMSC: usize = 0x10;
const RTC_RIS: usize = 0x14;
const RTC_MIS: usize = 0x18;
const RTC_ICR: usize = 0x1c;
const RTC_PERIPH_ID0: usize = 0xfe0;

fn rtc_read(reg: usize) -> u32 {
    // SAFETY: init maps the PL031's registers at abi::RTC for devices alone.
    unsafe { core::ptr::read_volatile((abi::RTC + reg) as *const u32) }
}

fn rtc_write(reg: usize, v: u32) {
    // SAFETY: as above.
    unsafe { core::ptr::write_volatile((abi::RTC + reg) as *mut u32, v) }
}

/// Clears the PL031's interrupt and acknowledges it; false if the device cannot be a backup.
/// VirtualBox's PL031 ignores RTCICR (its line stays up after the first match) and inverts
/// IMSC: masking it then takes whichever IMSC value drops the line, and the interrupt is not
/// acknowledged unless the line is down (acknowledged up, it stormed `devices`, which starved
/// `fs` at boot).
fn rtc_clear() -> bool {
    rtc_write(RTC_ICR, 1);
    let usable = rtc_read(RTC_RIS) == 0;
    if !usable {
        rtc_write(RTC_IMSC, 0);
        if rtc_read(RTC_MIS) != 0 {
            rtc_write(RTC_IMSC, 1);
        }
    }
    if rtc_read(RTC_MIS) == 0 {
        ipc().seL4_IRQHandler_Ack(abi::CAP_RTC_IRQ as seL4_Word);
    }
    usable
}

/// The timer thread's target (`usertimer`), and its stack.
static TIMER_TARGET: AtomicU64 = AtomicU64::new(u64::MAX);
static mut TIMER_STACK: [u128; 256] = [0; 256];

/// Starts the timer thread `init` made (ADR-47): its code and stack are here.
fn start_timer() {
    // Only the timer thread uses the stack (16-byte aligned: u128), from here on.
    let top = core::ptr::addr_of_mut!(TIMER_STACK) as usize + size_of::<[u128; 256]>();
    let regs = libos::sel4::seL4_UserContext {
        pc: usertimer::thread as *const () as seL4_Word,
        sp: top as seL4_Word,
        x0: abi::CAP_TIMER_ARM as seL4_Word,
        x1: abi::CAP_NOTIFICATION as seL4_Word,
        x2: &TIMER_TARGET as *const AtomicU64 as seL4_Word,
        ..Default::default()
    };
    let count = size_of::<libos::sel4::seL4_UserContext>() / size_of::<seL4_Word>();
    let err = ipc().seL4_TCB_WriteRegisters(
        abi::CAP_TIMER_TCB as seL4_Word,
        1,
        0,
        count as seL4_Word,
        &regs,
    );
    assert_eq!(err, 0, "devices: cannot start its timer thread");
}

#[derive(Clone, Copy)]
enum Wake {
    /// A caller waiting in `SLEEP`.
    Caller(Token),
    /// `fs` (`ALARM`).
    Fs,
    /// `net` (`ALARM` with `len` = 1).
    Net,
    /// `ui`'s timers (`ALARM` with `len` = 2).
    Ui,
    /// `usb`'s key repeat and command timeouts (`ALARM` with `len` = 3).
    Usb,
    /// `init`'s restart timer (`DevPage::init_deadline`).
    Init,
    /// A program's `poll` timeout (`READY_AT`, ADR-30): signal its ready notification.
    Ready(u64),
}

fn dev_page() -> &'static abi::DevPage {
    // SAFETY: init maps the DevPage at DEV_PAGE before starting devices; its fields are atomics.
    unsafe { &*(abi::DEV_PAGE as *const abi::DevPage) }
}

fn ipc() -> &'static mut seL4_IPCBuffer {
    // SAFETY: init maps the IPC buffer there; devices is single-threaded.
    unsafe { &mut *(abi::IPC_BUFFER as *mut seL4_IPCBuffer) }
}

const PSCI_SYSTEM_OFF: u64 = 0x8400_0008;
pub(crate) const PSCI_SYSTEM_RESET: u64 = 0x8400_0009;

/// A PSCI call that does not return when it succeeds.
fn psci(function: u64) {
    // SAFETY: a plain register block; all-zero is valid.
    let mut args: seL4_ARM_SMCContext = unsafe { core::mem::zeroed() };
    args.x0 = function;
    let mut out: seL4_ARM_SMCContext = unsafe { core::mem::zeroed() };
    ipc().seL4_ARM_SMC_Call(abi::CAP_SMC as seL4_Word, &args, &mut out);
}

// PL061 registers.
const GPIO_DIR: usize = 0x400;
const GPIO_IS: usize = 0x404;
const GPIO_IBE: usize = 0x408;
const GPIO_IE: usize = 0x410;
const GPIO_MIS: usize = 0x418;
const GPIO_IC: usize = 0x41c;

fn gpio_read(reg: usize) -> u32 {
    // SAFETY: init maps the PL061's registers at abi::GPIO for devices alone.
    unsafe { core::ptr::read_volatile((abi::GPIO + reg) as *const u32) }
}

fn gpio_write(reg: usize, v: u32) {
    // SAFETY: as above.
    unsafe { core::ptr::write_volatile((abi::GPIO + reg) as *mut u32, v) }
}

/// Interrupt on both edges of the power button's pin: VirtualBox's PL061 implements no
/// single-edge interrupts. Either edge means the button was pressed.
fn watch_power_button(pin: u32) {
    let bit = 1 << pin;
    gpio_write(GPIO_DIR, gpio_read(GPIO_DIR) & !bit);
    gpio_write(GPIO_IS, gpio_read(GPIO_IS) & !bit);
    gpio_write(GPIO_IBE, gpio_read(GPIO_IBE) | bit);
    gpio_write(GPIO_IC, bit);
    gpio_write(GPIO_IE, gpio_read(GPIO_IE) | bit);
    ipc().seL4_IRQHandler_Ack(abi::CAP_IRQ as seL4_Word);
}

fn micros(ticks: u64, hz: u64) -> u64 {
    (ticks as u128 * 1_000_000 / hz as u128) as u64
}

fn ticks() -> u64 {
    let t: u64;
    // SAFETY: the kernel lets EL0 read the virtual counter.
    unsafe { core::arch::asm!("mrs {}, cntvct_el0", out(reg) t) };
    t
}

impl Devices {
    /// a program's `SLEEP` without a reply object: its ready notification is
    /// signalled at `at` (as `READY_AT`), and it is told `Pending`, so it asks again then.
    fn sleep_ready(&mut self, client: usize, at: u64, us: u64) -> Response {
        let mine =
            |s: &Option<(u64, Wake)>| matches!(s, Some((_, Wake::Ready(c))) if *c == client as u64);
        if let Some(s) = self.sleepers.iter_mut().find(|s| mine(s)) {
            *s = None;
        }
        let Some(free) = self.sleepers.iter().position(Option::is_none) else {
            return Response::err(Status::WouldBlock);
        };
        self.sleepers[free] = Some((at, Wake::Ready(client as u64)));
        self.asleep[client] = (at, us);
        self.rearm();
        Response::err(Status::Pending)
    }

    /// The clock's base (µs since the epoch at counter 0) with the slew applied so far: 0.5 ms
    /// a second (500 ppm), never past its total. A finished slew is folded into the base.
    fn wall_base(&mut self) -> u64 {
        let base = dev_page().wall_base_us.load(Ordering::Acquire);
        let Some((total, start)) = self.slew else {
            return base;
        };
        let elapsed = micros(ticks() - start, self.hz) as i64;
        let applied = (elapsed / 2000).min(total.abs()) * total.signum();
        let now = base.saturating_add_signed(applied);
        if applied == total {
            dev_page().wall_base_us.store(now, Ordering::Release);
            self.slew = None;
        }
        now
    }

    /// Arms the timer thread for the earliest pending deadline, or disarms it, and its backup.
    fn rearm(&mut self) {
        self.arm_timer();
        self.backup();
    }

    fn arm_timer(&mut self) {
        let Some(next) = self.sleepers.iter().flatten().map(|&(d, _)| d).min() else {
            self.timer.disarm();
            self.armed = None;
            return;
        };
        if self.armed == Some(next) {
            return;
        }
        match self.timer.arm(ipc(), next) {
            Ok(target) => self.armed = Some(target),
            // Cannot happen with init's caps. Not printed (ui may be waiting on devices): end,
            // init logs the code and starts devices again.
            Err(_) => libos::exit(70),
        }
    }

    /// The backup alarm for the target armed: in RTC seconds, from the target alone (so a
    /// target armed again writes nothing), never in the past (the PL031 would wait a lap).
    fn backup(&mut self) {
        let hz = self.hz;
        let armed = self.armed;
        let Some(b) = self.backup.as_mut() else {
            return;
        };
        let want = armed.map(|t| b.base + t.div_ceil(hz) + 2);
        if want == b.set {
            return;
        }
        match want {
            Some(m) => {
                let m = m.max(rtc_read(RTC_DR) as u64 + 1);
                rtc_write(RTC_MR, m as u32);
                rtc_write(RTC_IMSC, 1);
            }
            None => rtc_write(RTC_IMSC, 0),
        }
        b.set = want;
    }

    /// The PL031's alarm: if the timer is over a second late, it is armed again (it fires at
    /// once).
    fn backup_fired(&mut self) {
        // No backup (any more): the line is masked; touching IMSC again would raise it.
        if self.backup.is_none() {
            return;
        }
        if !rtc_clear() {
            self.backup = None;
            return;
        }
        let now = ticks();
        if let Some(b) = self.backup.as_mut() {
            b.base = (rtc_read(RTC_DR) as u64).saturating_sub(now / self.hz);
            b.set = None;
        }
        if self.armed.is_some_and(|t| now > t + self.hz) {
            self.rescues += 1;
            self.armed = None;
        }
        self.rearm();
    }
}

impl Handler for Devices {
    fn request(&mut self, ctx: &mut Ctx, badge: u64, req: Request) -> Reply {
        // Power, fs's alarm and entropy input: system processes and root only.
        let privileged = matches!(
            req.handle,
            abi::devices::SHUTDOWN
                | abi::devices::REBOOT
                | abi::devices::ALARM
                | abi::devices::ADD_ENTROPY
                | abi::devices::SET_WALL_CLOCK
                | abi::devices::ADJUST_WALL_CLOCK
                | abi::devices::WATCHDOG
        );
        if req.op == Op::Control && privileged && ipc::badge_uid(badge) != 0 {
            return Reply::Now(Response::err(Status::NotPermitted));
        }
        let client = ipc::badge_client(badge) as usize;
        let sleep = (req.op, req.handle) == (Op::Control, abi::devices::SLEEP);
        // Another request: the client is not asleep any more (or an ended one's index is reused).
        let asleep = self.asleep.get_mut(client).map(core::mem::take);
        match (req.op, req.handle) {
            (Op::Control, abi::devices::SLEEP) => {
                let delta = (req.offset as u128 * self.hz as u128 / 1_000_000) as u64;
                if delta == 0 {
                    return Reply::Now(Response::ok(0));
                }
                let now = ticks();
                // The same `SLEEP` asked again after `Pending`: done once its deadline passed.
                // Over a second after it, an ended client's leftover: a new sleep.
                if let Some((at, us)) = asleep
                    .filter(|&(at, us)| sleep && at != 0 && us == req.offset && now < at + self.hz)
                {
                    if now >= at {
                        return Reply::Now(Response::ok(0));
                    }
                    return Reply::Now(self.sleep_ready(client, at, us));
                }
                if !ipc::badge_daemon(badge)
                    && ctx.free() <= RESERVED_REPLIES
                    && client < self.asleep.len()
                {
                    return Reply::Now(self.sleep_ready(client, now + delta, req.offset));
                }
                let (Some(free), Some(token)) =
                    (self.sleepers.iter().position(Option::is_none), ctx.defer())
                else {
                    return Reply::Now(Response::err(Status::WouldBlock));
                };
                self.sleepers[free] = Some((ticks() + delta, Wake::Caller(token)));
                self.rearm();
                Reply::Later
            }
            (Op::Control, abi::devices::ALARM) => {
                let delta = (req.offset as u128 * self.hz as u128 / 1_000_000) as u64;
                let who = match req.len {
                    1 => Wake::Net,
                    2 => Wake::Ui,
                    3 => Wake::Usb,
                    _ => Wake::Fs,
                };
                let at = ticks() + delta.max(1);
                // One entry per alarm client, at its earliest deadline: clients ask again after
                // each wake-up, so none is lost, and they cannot fill the table.
                let same = |w: &Wake| core::mem::discriminant(w) == core::mem::discriminant(&who);
                if let Some(Some((t, _))) = self
                    .sleepers
                    .iter_mut()
                    .find(|s| s.as_ref().is_some_and(|(_, w)| same(w)))
                {
                    *t = (*t).min(at);
                } else {
                    let Some(free) = self.sleepers.iter().position(Option::is_none) else {
                        return Reply::Now(Response::err(Status::WouldBlock));
                    };
                    self.sleepers[free] = Some((at, who));
                }
                self.rearm();
                Reply::Now(Response::ok(0))
            }
            (Op::Control, abi::devices::READY_AT) => {
                let client = ipc::badge_client(badge);
                let mine = |s: &Option<(u64, Wake)>| matches!(s, Some((_, Wake::Ready(c))) if *c == client);
                if let Some(s) = self.sleepers.iter_mut().find(|s| mine(s)) {
                    *s = None;
                }
                if req.offset != 0 {
                    let delta = (req.offset as u128 * self.hz as u128 / 1_000_000) as u64;
                    let Some(free) = self.sleepers.iter().position(Option::is_none) else {
                        return Reply::Now(Response::err(Status::WouldBlock));
                    };
                    self.sleepers[free] = Some((ticks() + delta.max(1), Wake::Ready(client)));
                }
                self.rearm();
                Reply::Now(Response::ok(0))
            }
            (Op::Control, abi::devices::TIMER_LATE) => {
                let ms = |t: u64| (micros(t, self.hz) / 1000).min(u32::MAX as u64);
                let thread = usertimer::LATE.load(Ordering::Relaxed);
                Reply::Now(Response::ok(ms(thread) << 32 | ms(self.late)))
            }
            (Op::Control, abi::devices::TIMER_RESCUES) => {
                let again = usertimer::REYIELDS
                    .load(Ordering::Relaxed)
                    .min(u32::MAX as u64);
                Reply::Now(Response::ok(
                    again << 32 | self.rescues.min(u32::MAX as u64),
                ))
            }
            (Op::Control, abi::devices::SHUTDOWN) => {
                psci(PSCI_SYSTEM_OFF);
                Reply::Now(Response::err(Status::NotPermitted))
            }
            (Op::Control, abi::devices::REBOOT) => {
                psci(PSCI_SYSTEM_RESET);
                Reply::Now(Response::err(Status::NotPermitted))
            }
            (Op::Control, abi::devices::RANDOM) => Reply::Now(Response::ok(self.random.next())),
            (Op::Control, abi::devices::WATCHDOG) if req.offset == 1 && self.test => {
                watchdog::stop_soft();
                Reply::Now(Response::ok(0))
            }
            (Op::Control, abi::devices::WATCHDOG) if req.offset == 2 => {
                Reply::Now(Response::ok(self.fed as u64))
            }
            (Op::Control, abi::devices::WATCHDOG) => {
                // ADR-61: the software watchdog on every machine, the hardware one too.
                self.fed = true;
                watchdog::feed_soft(self.hz);
                if let Some(w) = self.watchdog.as_mut() {
                    w.feed();
                }
                Reply::Now(Response::ok(0))
            }
            (Op::Control, abi::devices::ADD_ENTROPY) => {
                self.random.add(req.offset);
                Reply::Now(Response::ok(0))
            }
            (Op::Control, abi::devices::PCI_COUNT) => Reply::Now(Response::ok(
                self.pci.as_ref().map_or(0, |p| p.count as u64),
            )),
            (Op::Control, abi::devices::PCI_INFO) => {
                match self.pci.as_ref().and_then(|p| p.field(req.offset)) {
                    Some(v) => Reply::Now(Response::ok(v)),
                    None => Reply::Now(Response::err(Status::NotFound)),
                }
            }
            (Op::Control, abi::devices::WALL_CLOCK) => {
                let base = self.wall_base();
                Reply::Now(Response::ok((base + micros(ticks(), self.hz)) / 1_000_000))
            }
            (Op::Control, abi::devices::WALL_CLOCK_US) => {
                let base = self.wall_base();
                Reply::Now(Response::ok(base + micros(ticks(), self.hz)))
            }
            (Op::Control, abi::devices::ADJUST_WALL_CLOCK) => {
                // What is left of an earlier slew is applied at once first.
                let base = self.wall_base();
                dev_page().wall_base_us.store(base, Ordering::Release);
                self.slew = Some((req.offset as i64, ticks()));
                Reply::Now(Response::ok(0))
            }
            (Op::Control, abi::devices::SET_WALL_CLOCK)
                if req.len <= abi::devices::clock::MANUAL =>
            {
                let base = req.offset.saturating_sub(micros(ticks(), self.hz)).max(1);
                self.slew = None;
                dev_page().wall_base_us.store(base, Ordering::Release);
                dev_page().clock_source.store(req.len, Ordering::Release);
                Reply::Now(Response::ok(0))
            }
            (Op::Control, abi::devices::CLOCK_SOURCE) => Reply::Now(Response::ok(
                dev_page().clock_source.load(Ordering::Acquire),
            )),
            _ => Reply::Now(Response::err(Status::BadRequest)),
        }
    }

    fn notified(&mut self, ctx: &mut Ctx, bits: u64) {
        if bits & NOTIFY_IRQ != 0
            && let Some(pin) = self.power_pin
        {
            let pressed = gpio_read(GPIO_MIS) & (1 << pin) != 0;
            gpio_write(GPIO_IC, gpio_read(GPIO_MIS));
            ipc().seL4_IRQHandler_Ack(abi::CAP_IRQ as seL4_Word);
            if pressed {
                // init starts `poweroff`, which writes the disk cache back and powers off; if
                // that cannot be done, power off at once.
                let init = libos::Handle::from_slot(abi::CAP_INIT);
                if init.control(abi::init::POWER_BUTTON, 0).is_err() {
                    psci(PSCI_SYSTEM_OFF);
                }
            }
        }
        if bits & abi::NOTIFY_INIT_TIMER != 0 {
            // init's restart timer: one entry, replaced by the latest deadline.
            let deadline = dev_page().init_deadline.load(Ordering::Acquire);
            self.sleepers
                .iter_mut()
                .filter(|s| matches!(s, Some((_, Wake::Init))))
                .for_each(|s| *s = None);
            if deadline != u64::MAX
                && let Some(free) = self.sleepers.iter().position(Option::is_none)
            {
                self.sleepers[free] = Some((deadline, Wake::Init));
            }
            self.rearm();
        }
        if bits & abi::NOTIFY_RTC != 0 {
            self.backup_fired();
        }
        if bits & NOTIFY_TIMER == 0 {
            return;
        }
        // The thread fired (its target came) and waits to be armed again.
        self.armed = None;
        let now = ticks();
        for s in &mut self.sleepers {
            if let Some((deadline, token)) = *s
                && deadline <= now
            {
                self.late = self.late.max(now - deadline);
                match token {
                    Wake::Caller(token) => ctx.respond(token, Response::ok(0)),
                    Wake::Fs => ipc().seL4_Signal(abi::CAP_ALARM as seL4_Word),
                    Wake::Net => ipc().seL4_Signal(abi::CAP_NET_ALARM as seL4_Word),
                    Wake::Ui => ipc().seL4_Signal(abi::CAP_UI_ALARM as seL4_Word),
                    Wake::Usb => ipc().seL4_Signal(abi::CAP_USB_ALARM as seL4_Word),
                    Wake::Init => ipc().seL4_Signal(abi::CAP_INIT_ALARM as seL4_Word),
                    Wake::Ready(client) => server::ready(client),
                }
                *s = None;
            }
        }
        self.rearm();
    }
}

fn main(args: libos::Args) -> i64 {
    // init passes "power=<pin>" when the DTB wires a power button to the GPIO.
    let power_pin = args
        .iter()
        .find_map(|a| a.strip_prefix("power="))
        .and_then(|p| p.parse().ok());
    if let Some(pin) = power_pin {
        watch_power_button(pin);
    }
    // init passes "pci-mmio=<base>:<len>" and "pci-irq=<spi>" when the DTB has a PCIe bridge.
    let hex = |s: &str| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok();
    let pci = args
        .iter()
        .find_map(|a| a.strip_prefix("pci-mmio=")?.split_once(':'))
        .and_then(|(base, len)| Some((hex(base)?, hex(len)?)))
        .zip(
            args.iter()
                .find_map(|a| a.strip_prefix("pci-irq=")?.parse().ok()),
        )
        .map(|((base, len), irq)| pci::scan(base, len, irq));
    let hz: u64;
    // SAFETY: CNTFRQ_EL0 is readable from EL0 whenever the counter is.
    unsafe { core::arch::asm!("mrs {}, cntfrq_el0", out(reg) hz) };
    // SAFETY: init maps the PL031's registers at abi::RTC; RTCDR (offset 0) is the time in seconds.
    let wall = unsafe { core::ptr::read_volatile(abi::RTC as *const u32) } as u64;
    // The clock as set before a restart, if it was; else the RTC's.
    if dev_page().wall_base_us.load(Ordering::Acquire) == 0 {
        let base = (wall * 1_000_000).saturating_sub(micros(ticks(), hz));
        dev_page().wall_base_us.store(base, Ordering::Release);
    }
    let mut devices = Devices {
        power_pin,
        pci,
        random: random::Random::new(wall),
        watchdog: None,
        test: args.iter().any(|a| a == "selftest"),
        fed: false,
        hz,
        slew: None,
        sleepers: [None; SLEEPERS],
        asleep: [(0, 0); 256],
        timer: usertimer::Timer {
            sched_control: abi::CAP_SCHED_CONTROL as seL4_Word,
            sc: abi::CAP_TIMER_SC as seL4_Word,
            tcb: abi::CAP_TIMER_TCB as seL4_Word,
            arm: abi::CAP_TIMER_ARM as seL4_Word,
            target: &TIMER_TARGET,
            hz,
        },
        armed: None,
        late: 0,
        backup: None,
        rescues: 0,
    };
    // The backup alarm, if init gave the PL031's interrupt and the device is a PL031.
    if args.iter().any(|a| a == "rtc-alarm") && rtc_read(RTC_PERIPH_ID0) & 0xff == 0x31 && {
        rtc_write(RTC_IMSC, 0);
        rtc_clear()
    } {
        devices.backup = Some(Backup {
            base: (rtc_read(RTC_DR) as u64).saturating_sub(ticks() / hz),
            set: None,
        });
    }
    start_timer();
    let list = devices.pci.as_ref().map_or(&[][..], |p| &p.list[..p.count]);
    // The network cards, for init to start a `nic` for each.
    let cards = list.iter().filter(|d| {
        d.vendor == 0x1af4 && matches!(d.device, 0x1000 | 0x1041)
            || d.vendor == abi::nic::INTEL && matches!(d.device, abi::nic::E1000E | abi::nic::IGB)
    });
    for (slot, card) in dev_page().nics.iter().zip(cards) {
        slot.store(card.bdf as u32 + 1, Ordering::Release);
    }
    // ADR-61: the software watchdog, on every machine, for the boot.
    watchdog::start_soft(hz);
    // ADR-60: the hardware watchdog, armed for the boot.
    match watchdog::Watchdog::start(list) {
        Ok(w) => {
            devices.watchdog = Some(w);
            libos::println!("devices: watchdog armed (i6300esb)");
        }
        Err("none") => {}
        Err(e) => libos::println!("devices: watchdog not used: {e}"),
    }
    // virtio-rng, when there is one.
    match rng::read(list) {
        Ok(bytes) => {
            devices.random.add_bytes(&bytes);
            libos::println!("devices: virtio-rng: 64 bytes mixed into the random pool");
        }
        Err("none") => {}
        Err(e) => libos::println!("devices: virtio-rng not used: {e}"),
    }
    // A devices started again has none of the old one's deadlines: each alarm client is woken
    // once to ask again (they check what is due). NBSend: a slot init left empty is ignored.
    for cap in [
        abi::CAP_ALARM,
        abi::CAP_NET_ALARM,
        abi::CAP_UI_ALARM,
        abi::CAP_USB_ALARM,
        abi::CAP_INIT_ALARM,
    ] {
        ipc().seL4_NBSend(
            cap as seL4_Word,
            libos::sel4::seL4_MessageInfo::new(0, 0, 0, 0),
        );
    }
    // Nothing is printed from here on (prints go through ui, which may now call devices).
    let _ = libos::Handle::from_slot(abi::CAP_INIT).control(abi::init::DEVICES_READY, 0);
    server::run(&mut devices)
}
