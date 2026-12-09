//! The xHCI controller and HID keyboards and pointers (ADR-25; in `usb` since
//! earlier, ADR-49): their reports become typed bytes and pointer events for `ui`.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::time::Duration;

use libos::sel4 as sys;
use usb_hid::{Keyboard, Mouse, Pointer};
use xhci::{Event, Kind, Xhci};

/// Key repeat: first after 500 ms, then 30 per second.
const REPEAT_DELAY_US: u64 = 500_000;
const REPEAT_EVERY_US: u64 = 33_000;
/// How long a USB command may take before `wait` gives up once.
const WAIT_US: u64 = 50_000;

pub fn now_us() -> u64 {
    libos::now().as_micros() as u64
}

/// ADR-51: the controller through `dmaguard`. A refusal means this driver asked
/// for what it must not (`init` is ending it): stop here.
fn guard(code: u64, offset: u64, len: u64) -> u64 {
    libos::Handle::from_slot(abi::dmaguard::CAP_GUARD)
        .call(ipc::Op::Control, code, offset, len)
        .expect("dmaguard refused a request")
}

/// requests gathered between `begin` and `end` (a USB interrupt's writes), sent as
/// one `BATCH` from the last page of the DMA region.
struct Guarded {
    /// Gathering, and how many entries so far.
    batch: core::cell::Cell<Option<usize>>,
}

// SAFETY: usb is single-threaded; GUARD is only touched from its one thread.
unsafe impl Sync for Guarded {}

static GUARD: Guarded = Guarded {
    batch: core::cell::Cell::new(None),
};

/// The batch page: the DMA region's last (xhci is given the rest).
const BATCH_AT: usize = DMA_LEN - abi::PAGE;

impl Guarded {
    /// One request, or one more entry of the batch being gathered.
    fn ask(&self, code: u64, offset: u64, len: u64) {
        let Some(n) = self.batch.get() else {
            guard(code, offset, len);
            return;
        };
        let at = abi::DMA + BATCH_AT + n * abi::dmaguard::BATCH_ENTRY;
        for (k, w) in [code, offset, len].into_iter().enumerate() {
            // SAFETY: the batch page, the DMA region's last, which xhci never uses.
            unsafe { core::ptr::write_volatile((at + 8 * k) as *mut u64, w) };
        }
        self.batch.set(Some(n + 1));
        if n + 1 == abi::dmaguard::BATCH_MAX {
            self.send();
        }
    }

    fn send(&self) {
        if let Some(n @ 1..) = self.batch.get() {
            guard(abi::dmaguard::BATCH, BATCH_AT as u64, n as u64);
            self.batch.set(Some(0));
        }
    }
}

impl xhci::Guard for Guarded {
    fn write(&self, reg: usize, value: u32) {
        self.ask(abi::dmaguard::REG | 4 << 8, reg as u64, value as u64);
    }

    fn begin(&self) {
        self.batch.set(Some(0));
    }

    fn end(&self) {
        self.send();
        self.batch.set(None);
    }

    fn object(&self, kind: u8, bytes: usize, shadow: Option<usize>) -> usize {
        let shadow = shadow.map_or(0, |s| s as u64 + 1);
        guard(
            abi::dmaguard::OBJECT,
            kind as u64,
            bytes as u64 | shadow << 32,
        ) as usize
    }

    fn sync(&self, obj: usize, from: usize, count: usize, clear: bool) {
        let arg = (clear as u64) << 32 | (from as u64) << 16 | count as u64;
        self.ask(abi::dmaguard::SYNC, obj as u64, arg);
    }

    fn control(&self) -> (usize, u64) {
        (
            abi::dmaguard::CONTROL,
            guard(abi::dmaguard::CONTROL_PA, 0, 0),
        )
    }

    fn clean(&self, va: usize, len: usize) {
        libos::dma::to_device(va, len);
    }

    fn clean_invalidate(&self, va: usize, len: usize) {
        libos::dma::from_device(va, len);
    }
}

fn ipc() -> &'static mut sys::seL4_IPCBuffer {
    // SAFETY: init maps the IPC buffer there; usb is single-threaded.
    unsafe { &mut *(abi::IPC_BUFFER as *mut sys::seL4_IPCBuffer) }
}

/// Acknowledges the xHCI line (a signal to `init` if the line is shared, ADR-24).
fn ack_irq() {
    ipc().seL4_IRQHandler_Ack(abi::CAP_IRQ as sys::seL4_Word);
}

/// Asks `devices` to signal `usb` (`NOTIFY_TIMER`) in `us` microseconds.
pub fn alarm(us: u64) {
    let devices = libos::Handle::from_slot(abi::CAP_DEVICES);
    let _ = devices.call(ipc::Op::Control, abi::devices::ALARM, us.max(1), 3);
}

/// Blocks until the controller interrupts or `WAIT_US` passes.
fn wait() {
    ack_irq();
    alarm(WAIT_US);
    ipc().seL4_Wait(abi::CAP_NOTIFICATION as sys::seL4_Word);
}

pub struct Usb {
    xhci: Xhci,
    keyboard: Keyboard,
    /// Pointer devices and their report layouts, by slot.
    pointers: Vec<(u8, Pointer)>,
    /// The key that repeats while held, and when it repeats next.
    pub repeat: Option<(u8, u64)>,
}

/// A transfer's end: the bytes moved (and what came in), or the xHCI completion code.
pub type Transfer = Result<(u32, Vec<u8>), u32>;

/// What a burst of USB events produced.
#[derive(Default)]
pub struct Input {
    pub bytes: Vec<u8>,
    pub mice: Vec<Mouse>,
    pub max: Vec<(u32, u32)>,
    /// USB pipes: transfers that ended, and devices unplugged (their slots).
    pub transfers: Vec<(u8, u8, Transfer)>,
    pub removed: Vec<u8>,
}

/// The controller's DMA memory: 64 KiB used on QEMU with a keyboard and a tablet,
/// so 512 KiB leaves room for more devices; was 2 MiB (`abi::DMA_SIZE`).
const DMA_LEN: usize = 512 << 10;

impl Usb {
    /// Finds the xHCI controller, starts it and sets up what is plugged in.
    pub fn start(log: &mut dyn FnMut(&str)) -> Result<Usb, String> {
        let mut list = [abi::PciInfo::default(); 32];
        let n = libos::sys::pci_devices(&mut list).map_err(|e| format!("PCI list: {e:?}"))?;
        let dev = list[..n]
            .iter()
            .find(|d| d.class == 0x0c0330)
            .ok_or_else(|| String::from("no xHCI controller on the PCIe bus"))?;
        let mmio = libos::sys::map_pci(dev.bdf, 0).map_err(|e| format!("BAR 0: {e:?}"))?;
        let dma_pa = libos::sys::dma_alloc(DMA_LEN).map_err(|e| format!("DMA: {e:?}"))?;
        libos::sys::pci_irq(dev.irq).map_err(|e| format!("IRQ: {e:?}"))?;
        let mut delay = |ms: u32| {
            let _ = libos::sleep(Duration::from_millis(ms as u64));
        };
        // SAFETY: init mapped BAR 0 at `mmio` (read-only), the DMA region at abi::DMA and the
        // control zone at CONTROL for usb.
        let xhci = unsafe { Xhci::new(mmio, abi::DMA, dma_pa, BATCH_AT, &GUARD, &mut delay) }
            .map_err(|e| format!("controller: {e:?}"))?;
        log(&format!(
            "usb: xHCI {:04x}:{:04x}, {} ports, irq {}",
            dev.vendor,
            dev.device,
            xhci.ports(),
            dev.irq
        ));
        let mut usb = Usb {
            xhci,
            keyboard: Keyboard::default(),
            pointers: Vec::new(),
            repeat: None,
        };
        let ports: Vec<u8> = (1..=usb.xhci.ports())
            .filter(|&p| usb.xhci.connected(p))
            .collect();
        for port in ports.into_iter().rev() {
            usb.attach(port, log);
        }
        log(&format!(
            "usb: xHCI DMA: {} of {} KiB used",
            usb.xhci.dma_used() >> 10,
            DMA_LEN >> 10
        ));
        ack_irq();
        Ok(usb)
    }

    fn attach(&mut self, port: u8, log: &mut dyn FnMut(&str)) {
        let mut delay = |ms: u32| {
            let _ = libos::sleep(Duration::from_millis(ms as u64));
        };
        let speed = self.xhci.speed(port);
        match self.xhci.enumerate(port, &mut wait, &mut delay) {
            Ok(d) => {
                let (slot, kind, interval) = (d.slot, d.kind, d.interval_ms);
                let detail = format!(
                    "{:04x}:{:04x}, HID {:?}, slot {slot}, report {} bytes",
                    d.id.0,
                    d.id.1,
                    d.interfaces,
                    d.report_descriptor.len()
                );
                let what = match kind {
                    Kind::Other => {
                        let (c, sub, proto) = d.class;
                        let n = d.endpoints.len();
                        log(&format!(
                            "usb: USB device class {c:02x}:{sub:02x}:{proto:02x} on port {port} \
                             ({:04x}:{:04x}, slot {slot}, {n} endpoints): for USB pipes",
                            d.id.0, d.id.1
                        ));
                        return;
                    }
                    Kind::Keyboard => "keyboard",
                    Kind::Pointer => match Pointer::parse(&d.report_descriptor) {
                        Some(p) => {
                            let what = if p.absolute { "tablet" } else { "mouse" };
                            self.pointers.push((slot, p));
                            what
                        }
                        None => "pointer (report not understood)",
                    },
                };
                log(&format!(
                    "usb: USB {what} on port {port} ({detail}, every {interval} ms)"
                ));
            }
            Err(xhci::Error::Unsupported) => {
                let c = &self.xhci.last_config;
                let hex: String = c.iter().take(64).map(|b| format!("{b:02x}")).collect();
                log(&format!(
                    "usb: USB device on port {port} is not a keyboard or mouse \
                     (nor has endpoints for pipes; configuration {hex})"
                ));
            }
            Err(e) => log(&format!(
                "usb: USB device on port {port} (speed {speed}): {e:?}"
            )),
        }
    }

    /// After the controller's interrupt: reports become bytes and pointer events; plugged and
    /// unplugged devices are set up or forgotten.
    pub fn interrupt(&mut self, log: &mut dyn FnMut(&str)) -> Input {
        self.xhci.handle_interrupt();
        let input = self.take_input(log);
        ack_irq();
        input
    }

    /// The events read already but not handled (also those a synchronous wait read).
    pub fn take_input(&mut self, log: &mut dyn FnMut(&str)) -> Input {
        let mut input = Input::default();
        for e in self.xhci.take_events() {
            match e {
                Event::Report { slot, data } => {
                    if let Some((_, p)) = self.pointers.iter().find(|p| p.0 == slot) {
                        if let Some(m) = p.report(&data) {
                            input.mice.push(m);
                            input.max.push(p.max);
                        }
                    } else {
                        let held = self.keyboard.report(&data, &mut input.bytes);
                        self.repeat = match (held, self.repeat) {
                            (None, _) => None,
                            (Some(k), Some((r, at))) if k == r => Some((r, at)),
                            (Some(k), _) => {
                                alarm(REPEAT_DELAY_US);
                                Some((k, now_us() + REPEAT_DELAY_US))
                            }
                        };
                    }
                }
                Event::Port {
                    port,
                    connected: true,
                } => self.attach(port, log),
                Event::Transfer {
                    slot,
                    endpoint,
                    result,
                } => input.transfers.push((slot, endpoint, result)),
                Event::Port { port, .. } => {
                    let gone = self.xhci.devices.iter().filter(|d| d.port == port);
                    input.removed.extend(gone.map(|d| d.slot));
                    self.xhci.remove(port, &mut wait);
                    self.pointers
                        .retain(|(slot, _)| self.xhci.devices.iter().any(|d| d.slot == *slot));
                    self.repeat = None;
                    log(&format!("usb: USB device on port {port} unplugged"));
                }
            }
        }
        input
    }

    /// The devices found, for `LIST`.
    pub fn devices(&self) -> &[xhci::Device] {
        &self.xhci.devices
    }

    /// Starts a transfer on a pipe (`xhci::Xhci::transfer`).
    pub fn transfer(
        &mut self,
        slot: u8,
        ep: u8,
        out: &[u8],
        len: usize,
    ) -> Result<(), xhci::Error> {
        self.xhci.transfer(slot, ep, out, len)
    }

    /// Ends a pipe's transfer in flight (its caller's timeout passed).
    /// Test builds: the "bad driver" (`xhci::Xhci::attack`).
    pub fn attack(&mut self, pa: u64) {
        self.xhci.attack(pa);
    }

    pub fn cancel(&mut self, slot: u8, ep: u8) -> Result<(), xhci::Error> {
        let r = self.xhci.cancel(slot, ep, &mut wait);
        // `wait` acknowledges an interrupt before the next: the last one is acknowledged here,
        // or the line stays held and no event comes again.
        ack_irq();
        r
    }

    /// a class request on endpoint 0 (`xhci::Xhci::class_control`).
    pub fn class_control(
        &mut self,
        slot: u8,
        setup: [u8; 8],
        data: &mut [u8],
    ) -> Result<usize, xhci::Error> {
        let r = self.xhci.class_control(slot, setup, data, &mut wait);
        ack_irq();
        r
    }

    /// After a stall: the endpoint works again.
    pub fn clear_halt(&mut self, slot: u8, ep: u8) -> Result<(), xhci::Error> {
        let r = self.xhci.clear_halt(slot, ep, &mut wait);
        ack_irq();
        r
    }

    /// `NOTIFY_TIMER`: the bytes of a held key, if its repeat is due.
    pub fn tick(&mut self, out: &mut Vec<u8>) {
        let Some((key, at)) = self.repeat else { return };
        let now = now_us();
        if now + 1000 < at {
            // An earlier alarm (devices keeps one per client, the soonest): ask again.
            alarm(at - now);
            return;
        }
        self.keyboard.bytes(key, out);
        self.repeat = Some((key, now + REPEAT_EVERY_US));
        alarm(REPEAT_EVERY_US);
    }
}
