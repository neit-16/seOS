//! A minimal xHCI driver: what USB keyboards and mice need, and (ADR-49) the
//! bulk and interrupt endpoints of other devices, for class drivers in other processes. Devices
//! on root ports (no hubs), the control endpoint and their endpoints; events come through the
//! event ring and the controller's interrupt, never by polling. 64-bit registers are written
//! as two 32-bit halves (VirtualBox refuses 64-bit accesses to some devices, ADR-24).
//!
//! DMA memory: the caller hands over a physically contiguous region; it is cut into pages for
//! the device context array, the command and event rings, and per device its contexts, rings
//! and transfer buffers.
//!
//! Commands and control transfers are synchronous: the caller passes `wait`, which blocks until
//! the controller's interrupt (or a timeout) and returns; reports and port changes that arrive
//! meanwhile are kept for `take_events`.
//!
//! ADR-51: the controller goes through `dmaguard` ([`Guard`]). Registers are read
//! here, written there. Rings, input contexts and the device context base address array are
//! shadows in the DMA region, shown to the controller by `Guard::sync`; output contexts and the
//! event ring are control objects read in place; `dmaguard` makes the event ring segment table
//! and the scratchpad. Control objects are kept and reused (the control zone is small).
#![no_std]

extern crate alloc;

use alloc::vec;
use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};

const PAGE: usize = 4096;

/// How the driver reaches the controller through `dmaguard` (ADR-51).
pub trait Guard {
    /// Writes 4 bytes of `value` to the register at offset `reg` of BAR 0.
    fn write(&self, reg: usize, value: u32);
    /// A control object of `kind` (`dmacheck::xhci`) and `bytes`, with the driver's shadow of
    /// it at DMA region offset `shadow`, if any: its offset in the control zone. `SCRATCH`:
    /// `bytes` scratchpad pages, and the array listing them.
    fn object(&self, kind: u8, bytes: usize, shadow: Option<usize>) -> usize;
    /// Shows `count` entries from `from` of the shadowed object at control offset `obj` to the
    /// controller; `clear`: the object is zeroed first (a reused ring).
    fn sync(&self, obj: usize, from: usize, count: usize, clear: bool);
    /// The control zone: where it is mapped here (read-only), its physical address.
    fn control(&self) -> (usize, u64);
    /// The caches around DMA (ADR-58): before the controller reads `[va, va + len)` here.
    fn clean(&self, va: usize, len: usize);
    /// Before the controller writes `[va, va + len)`, and before reading what it wrote.
    fn clean_invalidate(&self, va: usize, len: usize);
    /// `write`s and `sync`s until `end` may be sent to `dmaguard` together (one
    /// request instead of one each), in order.
    fn begin(&self) {}
    fn end(&self) {}
}

use dmacheck::xhci as kind;
/// TRBs per ring (one page); the last is the link TRB back to the start.
const RING: usize = PAGE / 16;
/// Devices handled at once.
pub const MAX_DEVICES: usize = 8;
/// `wait` calls without the awaited completion before giving up.
const PATIENCE: usize = 20;

const TRB_NORMAL: u32 = 1;
const TRB_SETUP: u32 = 2;
const TRB_DATA: u32 = 3;
const TRB_STATUS: u32 = 4;
const TRB_LINK: u32 = 6;
const TRB_ENABLE_SLOT: u32 = 9;
const TRB_DISABLE_SLOT: u32 = 10;
const TRB_ADDRESS_DEVICE: u32 = 11;
const TRB_CONFIGURE_EP: u32 = 12;
const TRB_EVALUATE_CONTEXT: u32 = 13;
const TRB_RESET_EP: u32 = 14;
const TRB_STOP_EP: u32 = 15;
const TRB_SET_TR_DEQUEUE: u32 = 16;
const TRB_TRANSFER_EVENT: u32 = 32;
const TRB_COMMAND_COMPLETION: u32 = 33;
const TRB_PORT_STATUS_CHANGE: u32 = 34;

const CC_SUCCESS: u32 = 1;
const CC_SHORT_PACKET: u32 = 13;
/// The device stalled the endpoint: it is halted until `clear_halt`.
pub const CC_STALL: u32 = 6;

const PORT_CCS: u32 = 1 << 0;
const PORT_PED: u32 = 1 << 1;
const PORT_PR: u32 = 1 << 4;
/// The write-1-to-clear change bits (CSC, PEC, WRC, OCC, PRC, PLC, CEC).
const PORT_CHANGES: u32 = 0x7f << 17;
const PORT_PRC: u32 = 1 << 21;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The controller or a device did not answer in time; at which step.
    Timeout(&'static str),
    /// A command or transfer ended with this xHCI completion code, at this step.
    Completion(u32, &'static str),
    NoMemory,
    /// Not a device this driver handles (a hub, no HID interface).
    Unsupported,
    /// The endpoint stalled and stays halted until `clear_halt`.
    Halted,
}

/// What a device is good for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// HID boot keyboard: 8-byte reports.
    Keyboard,
    /// Another HID device (a tablet or mouse): reports follow its report descriptor.
    Pointer,
    /// Not HID: its first interface's bulk and interrupt endpoints are configured
    /// for `transfer`.
    Other,
}

/// An endpoint of an `Other` device (from its endpoint descriptor).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Endpoint {
    /// Number, and bit 7 for IN.
    pub address: u8,
    /// Bits 0-1: 2 bulk, 3 interrupt.
    pub attributes: u8,
    pub max_packet: u16,
    pub interval: u8,
}

/// The largest transfer: a bulk endpoint's buffer, physically contiguous and inside one
/// 64 KiB-aligned block, so one TRB covers it. An interrupt endpoint's is one page.
pub const TRANSFER_MAX: usize = 64 << 10;

/// A configured endpoint of an `Other` device: its transfer ring and buffer.
struct Pipe {
    address: u8,
    dci: u8,
    ring: Ring,
    buf: (usize, u64),
    buf_len: usize,
    /// The length of the transfer in flight.
    busy: Option<u32>,
    /// It stalled: no transfer until `clear_halt`.
    halted: bool,
}

/// An enumerated HID device with its interrupt-in endpoint.
pub struct Device {
    pub slot: u8,
    pub port: u8,
    pub kind: Kind,
    /// The HID report descriptor (pointers; empty for keyboards).
    pub report_descriptor: Vec<u8>,
    /// Endpoint polling interval asked by the device, in ms.
    pub interval_ms: u32,
    /// USB vendor and product IDs.
    pub id: (u16, u16),
    /// Subclass and protocol of each HID interface (1, 1: boot keyboard; 1, 2: boot mouse).
    pub interfaces: Vec<(u8, u8)>,
    /// `Other`: the class, subclass and protocol of the interface used, and its endpoints.
    pub class: (u8, u8, u8),
    pub endpoints: Vec<Endpoint>,
    pipes: Vec<Pipe>,
    /// Endpoint 0 and its buffer page, kept for `clear_halt`.
    ep0: Option<Ring>,
    ctrl_pa: u64,
    /// The HID interrupt-in endpoint's context index (0: none, an `Other` device).
    dci: u8,
    max_packet: u16,
    int_in: Ring,
    /// Its data pages (`free_pages` when it goes) and control objects (`objs`).
    pages: Vec<usize>,
    objs: Vec<usize>,
    report_buf: (usize, u64),
}

/// Something the event ring reported, for the caller.
pub enum Event {
    /// An interrupt-in report from the device in `slot`.
    Report { slot: u8, data: Vec<u8> },
    /// A root port's connection changed (plugged or unplugged).
    Port { port: u8, connected: bool },
    /// A `transfer` on an `Other` device ended: the bytes moved (and, IN, what came), or the
    /// xHCI completion code.
    Transfer {
        slot: u8,
        endpoint: u8,
        result: Result<(u32, Vec<u8>), u32>,
    },
}

/// A producer ring (command or transfer): TRBs and the cycle bit.
struct Ring {
    /// The shadow (written here), the real ring's physical address and its control offset.
    va: usize,
    pa: u64,
    obj: usize,
    next: usize,
    cycle: bool,
    /// TRBs written since the last `flush`, from `start`; a reused ring is cleared first.
    start: usize,
    pending: usize,
    clear: bool,
}

impl Ring {
    fn new((va, pa, obj, clear): (usize, u64, usize, bool)) -> Ring {
        Ring {
            va,
            pa,
            obj,
            next: 0,
            cycle: true,
            start: 0,
            pending: 0,
            clear,
        }
    }

    /// Shows the TRBs written since the last flush to the controller (before a doorbell).
    fn flush(&mut self, g: &dyn Guard) {
        if self.pending > 0 || self.clear {
            g.sync(self.obj, self.start, self.pending, self.clear);
            (self.start, self.pending, self.clear) = (self.next, 0, false);
        }
    }

    /// Puts one TRB on the ring; the link TRB at the end toggles the cycle bit.
    fn push(&mut self, param: u64, status: u32, control: u32) {
        write_trb(
            self.va + self.next * 16,
            param,
            status,
            control | self.cycle as u32,
        );
        self.next += 1;
        self.pending += 1;
        if self.next == RING - 1 {
            // Toggle Cycle (bit 1), pointing back to the start.
            let link = self.va + (RING - 1) * 16;
            write_trb(
                link,
                self.pa,
                0,
                TRB_LINK << 10 | 1 << 1 | self.cycle as u32,
            );
            self.pending += 1;
            self.next = 0;
            self.cycle = !self.cycle;
        }
    }
}

fn write_trb(at: usize, param: u64, status: u32, control: u32) {
    // SAFETY: `at` is a TRB inside a ring page of the DMA region. The control word, which
    // holds the cycle bit, is written last so the controller never sees a half-written TRB.
    unsafe {
        write_volatile(at as *mut u32, param as u32);
        write_volatile((at + 4) as *mut u32, (param >> 32) as u32);
        write_volatile((at + 8) as *mut u32, status);
        core::sync::atomic::fence(core::sync::atomic::Ordering::Release);
        write_volatile((at + 12) as *mut u32, control);
    }
}

fn w32_at(at: usize, v: u32) {
    // SAFETY: callers pass addresses inside a context page of the DMA region.
    unsafe { write_volatile(at as *mut u32, v) }
}

/// A control object: kind, control offset, shadow (DMA offset), free for reuse.
struct Obj {
    kind: u8,
    ctl: usize,
    shadow: Option<usize>,
    free: bool,
}

pub struct Xhci {
    g: &'static dyn Guard,
    mmio: usize,
    control: usize,
    control_pa: u64,
    objs: Vec<Obj>,
    dcbaa_obj: usize,
    op: usize,
    rt: usize,
    db: usize,
    ports: u8,
    /// Bytes per context entry (32 or 64).
    ctx: usize,
    dma_va: usize,
    dma_pa: u64,
    dma_len: usize,
    next_page: usize,
    free_pages: Vec<usize>,
    dcbaa: usize,
    cmd: Ring,
    event: (usize, u64),
    event_next: usize,
    event_cycle: bool,
    /// The last command completion or control transfer event: (code, slot).
    done: Option<(u32, u8)>,
    reset_done: bool,
    events: Vec<Event>,
    pub devices: Vec<Device>,
    /// The last configuration descriptor read (what an unsupported device offers, for logs).
    pub last_config: Vec<u8>,
}

impl Xhci {
    fn r32(&self, at: usize) -> u32 {
        // SAFETY: `new`'s contract: the controller's registers are mapped there.
        unsafe { read_volatile(at as *const u32) }
    }

    fn w32(&self, at: usize, v: u32) {
        self.g.write(at - self.mmio, v);
    }

    /// A control object of `kind` with a shadow page: (shadow address, physical address of
    /// the real one, control offset, reused). A free one of the kind is reused.
    fn shadowed(&mut self, k: u8) -> Result<(usize, u64, usize, bool), Error> {
        if let Some(o) = self.objs.iter_mut().find(|o| o.free && o.kind == k) {
            o.free = false;
            let (ctl, shadow) = (o.ctl, o.shadow.unwrap_or(0));
            // SAFETY: the object's shadow page, in the DMA region.
            unsafe { core::ptr::write_bytes((self.dma_va + shadow) as *mut u8, 0, PAGE) };
            return Ok((
                self.dma_va + shadow,
                self.control_pa + ctl as u64,
                ctl,
                true,
            ));
        }
        let (va, _) = self.page()?;
        let shadow = va - self.dma_va;
        let ctl = self.g.object(k, PAGE, Some(shadow));
        self.objs.push(Obj {
            kind: k,
            ctl,
            shadow: Some(shadow),
            free: false,
        });
        Ok((va, self.control_pa + ctl as u64, ctl, false))
    }

    /// A control object of `kind` the controller writes: (address here, physical address).
    fn unshadowed(&mut self, k: u8) -> (usize, u64) {
        let ctl = match self.objs.iter_mut().find(|o| o.free && o.kind == k) {
            Some(o) => {
                o.free = false;
                o.ctl
            }
            None => {
                let ctl = self.g.object(k, PAGE, None);
                self.objs.push(Obj {
                    kind: k,
                    ctl,
                    shadow: None,
                    free: false,
                });
                ctl
            }
        };
        (self.control + ctl, self.control_pa + ctl as u64)
    }

    /// The index in `objs` of the object at control offset `ctl`.
    fn obj_of(&self, ctl: usize) -> usize {
        self.objs.iter().position(|o| o.ctl == ctl).unwrap_or(0)
    }

    /// Sets DCBAA entry `slot` (shadow, then shown to the controller).
    fn set_dcbaa(&mut self, slot: usize, pa: u64) {
        // SAFETY: the DCBAA's shadow page has an entry per slot.
        unsafe { write_volatile((self.dcbaa + 8 * slot) as *mut u64, pa) };
        let obj = self.objs[self.dcbaa_obj].ctl;
        self.g.sync(obj, slot, 1, false);
    }

    fn w64(&self, at: usize, v: u64) {
        self.w32(at, v as u32);
        self.w32(at + 4, (v >> 32) as u32);
    }

    fn portsc(&self, port: u8) -> usize {
        self.op + 0x400 + 0x10 * (port as usize - 1)
    }

    /// Bytes of the DMA region used so far (its high-water mark).
    pub fn dma_used(&self) -> usize {
        self.next_page * PAGE
    }

    /// `n` zeroed pages of the DMA region, physically contiguous inside one 64 KiB-aligned
    /// block (`n` ≤ 16): a free block if one is whole again, else fresh pages from the end.
    fn chunk(&mut self, n: usize) -> Result<(usize, u64), Error> {
        const BLOCK: usize = 64 << 10;
        let pages = |base: usize| (0..n).map(move |k| base + k * PAGE);
        // Offsets of the region whose physical address is 64 KiB-aligned.
        let first = (BLOCK - self.dma_pa as usize % BLOCK) % BLOCK;
        let free = (first..self.next_page * PAGE)
            .step_by(BLOCK)
            .find(|&b| pages(b).all(|o| self.free_pages.contains(&o)));
        let off = match free {
            Some(b) => {
                self.free_pages.retain(|o| !pages(b).any(|p| p == *o));
                b
            }
            None => {
                let from = self.next_page * PAGE;
                let b = from + (BLOCK - (self.dma_pa as usize + from) % BLOCK) % BLOCK;
                if b + n * PAGE > self.dma_len {
                    return Err(Error::NoMemory);
                }
                // Pages skipped to align stay usable one at a time.
                self.free_pages
                    .extend((self.next_page * PAGE..b).step_by(PAGE));
                self.next_page = b / PAGE + n;
                b
            }
        };
        // SAFETY: inside the DMA region, which only this driver uses.
        unsafe { core::ptr::write_bytes((self.dma_va + off) as *mut u8, 0, n * PAGE) };
        Ok((self.dma_va + off, self.dma_pa + off as u64))
    }

    /// A zeroed page of the DMA region: (virtual, physical).
    fn page(&mut self) -> Result<(usize, u64), Error> {
        let off = match self.free_pages.pop() {
            Some(off) => off,
            None => {
                let off = self.next_page * PAGE;
                if off + PAGE > self.dma_len {
                    return Err(Error::NoMemory);
                }
                self.next_page += 1;
                off
            }
        };
        // SAFETY: inside the DMA region, which only this driver uses.
        unsafe { core::ptr::write_bytes((self.dma_va + off) as *mut u8, 0, PAGE) };
        Ok((self.dma_va + off, self.dma_pa + off as u64))
    }

    /// Resets and starts the controller. `delay(ms)` sleeps.
    ///
    /// # Safety
    /// `mmio` must map the controller's BAR 0 (device memory, read-only), `dma_va` map
    /// `dma_len` bytes of RAM physically contiguous from `dma_pa`, and `g`'s control zone stay
    /// mapped, for as long as the value lives.
    pub unsafe fn new(
        mmio: usize,
        dma_va: usize,
        dma_pa: u64,
        dma_len: usize,
        g: &'static dyn Guard,
        delay: &mut dyn FnMut(u32),
    ) -> Result<Xhci, Error> {
        // SAFETY: the caller's contract; CAPLENGTH is the first byte.
        let caplen = unsafe { read_volatile(mmio as *const u8) } as usize;
        let (control, control_pa) = g.control();
        let mut x = Xhci {
            g,
            mmio,
            control,
            control_pa,
            objs: Vec::new(),
            dcbaa_obj: 0,
            op: mmio + caplen,
            rt: 0,
            db: 0,
            ports: 0,
            ctx: 32,
            dma_va,
            dma_pa,
            dma_len,
            next_page: 0,
            free_pages: Vec::new(),
            dcbaa: 0,
            cmd: Ring::new((0, 0, 0, false)),
            event: (0, 0),
            event_next: 0,
            event_cycle: true,
            done: None,
            reset_done: false,
            events: Vec::new(),
            devices: Vec::new(),
            last_config: Vec::new(),
        };
        let hcs1 = x.r32(mmio + 0x04);
        let hcs2 = x.r32(mmio + 0x08);
        let hcc1 = x.r32(mmio + 0x10);
        x.db = mmio + (x.r32(mmio + 0x14) & !3) as usize;
        x.rt = mmio + (x.r32(mmio + 0x18) & !0x1f) as usize;
        x.ports = (hcs1 >> 24) as u8;
        let slots = (hcs1 & 0xff).min(MAX_DEVICES as u32);
        if hcc1 & (1 << 2) != 0 {
            x.ctx = 64;
        }
        // Stop, then reset.
        x.w32(x.op, x.r32(x.op) & !1);
        x.settle(delay, |x| x.r32(x.op + 0x04) & 1 != 0)?;
        x.w32(x.op, 1 << 1);
        x.settle(delay, |x| x.r32(x.op) & (1 << 1) == 0)?;
        x.settle(delay, |x| x.r32(x.op + 0x04) & (1 << 11) == 0)?;
        x.w32(x.op + 0x38, slots);
        // Device context base addresses, and scratchpad buffers if the controller wants some.
        let (dcbaa, dcbaa_pa, _, _) = x.shadowed(kind::DCBAA)?;
        (x.dcbaa, x.dcbaa_obj) = (dcbaa, x.objs.len() - 1);
        let scratch = ((hcs2 >> 21) & 0x1f) << 5 | (hcs2 >> 27);
        if scratch > 0 {
            // dmaguard makes the pages and the array that lists them.
            let array = g.object(kind::SCRATCH, scratch.min(64) as usize, None);
            x.set_dcbaa(0, control_pa + array as u64);
        }
        x.w64(x.op + 0x30, dcbaa_pa);
        x.cmd = Ring::new(x.shadowed(kind::COMMAND_RING)?);
        x.w64(x.op + 0x18, x.cmd.pa | 1);
        // Interrupter 0: one event ring segment (its table is dmaguard's).
        x.event = x.unshadowed(kind::EVENT_RING);
        let erst_pa = control_pa + g.object(kind::ERST, 16, None) as u64;
        let ir = x.rt + 0x20;
        x.w32(ir + 0x08, 1);
        x.w64(ir + 0x18, x.event.1);
        x.w64(ir + 0x10, erst_pa);
        x.w32(ir + 0x04, 0); // no interrupt moderation: lowest latency
        x.w32(ir, 1 << 1 | 1); // IE, clear IP
        x.w32(x.op, 1 | 1 << 2); // run, with interrupts
        x.settle(delay, |x| x.r32(x.op + 0x04) & 1 == 0)?;
        Ok(x)
    }

    /// Waits up to about 100 ms for `done`, in 1 ms steps (reset and start only).
    fn settle(
        &self,
        delay: &mut dyn FnMut(u32),
        done: impl Fn(&Self) -> bool,
    ) -> Result<(), Error> {
        for _ in 0..100 {
            if done(self) {
                return Ok(());
            }
            delay(1);
        }
        if done(self) {
            Ok(())
        } else {
            Err(Error::Timeout("controller reset"))
        }
    }

    pub fn ports(&self) -> u8 {
        self.ports
    }

    /// The port's speed code: 1 full, 2 low, 3 high, 4 and up super speed.
    pub fn speed(&self, port: u8) -> u32 {
        (self.r32(self.portsc(port)) >> 10) & 0xf
    }

    pub fn connected(&self, port: u8) -> bool {
        self.r32(self.portsc(port)) & PORT_CCS != 0
    }

    /// Acknowledges the controller's interrupt and takes every new event off the ring. Call
    /// after each interrupt.
    pub fn handle_interrupt(&mut self) {
        let ir = self.rt + 0x20;
        self.g.begin();
        self.w32(self.op + 0x04, 1 << 3); // EINT
        self.w32(ir, self.r32(ir) | 1); // IP
        self.g.end();
        self.drain_events();
    }

    /// Reports and port changes, oldest first.
    pub fn take_events(&mut self) -> Vec<Event> {
        core::mem::take(&mut self.events)
    }

    /// the writes it makes (port changes, the next reports asked for, the dequeue
    /// pointer once at the end) go to `dmaguard` together.
    fn drain_events(&mut self) {
        self.g.begin();
        let start = self.event_next;
        let cycle = self.event_cycle;
        self.drain();
        if (self.event_next, self.event_cycle) != (start, cycle) {
            let dequeue = self.event.1 + (self.event_next * 16) as u64;
            self.w64(self.rt + 0x20 + 0x18, dequeue | 1 << 3); // and clear EHB
        }
        self.g.end();
    }

    fn drain(&mut self) {
        loop {
            let at = self.event.0 + self.event_next * 16;
            self.g.clean_invalidate(at, 16);
            // SAFETY: an event TRB in the event ring page.
            let (param, status, control) = unsafe {
                (
                    read_volatile(at as *const u64),
                    read_volatile((at + 8) as *const u32),
                    read_volatile((at + 12) as *const u32),
                )
            };
            if (control & 1 != 0) != self.event_cycle {
                return;
            }
            self.event_next += 1;
            if self.event_next == RING {
                self.event_next = 0;
                self.event_cycle = !self.event_cycle;
            }
            let code = status >> 24;
            match (control >> 10) & 0x3f {
                TRB_COMMAND_COMPLETION => self.done = Some((code, (control >> 24) as u8)),
                TRB_TRANSFER_EVENT => {
                    let (slot, dci) = ((control >> 24) as u8, ((control >> 16) & 0x1f) as u8);
                    if let Some(e) = self.pipe_done(slot, dci, code, status) {
                        // A pipe's: a transfer's end, or (None) a cancelled one stopping.
                        self.events.extend(e);
                        continue;
                    }
                    let Some(i) = self
                        .devices
                        .iter()
                        .position(|d| d.slot == slot && d.dci == dci && dci != 0)
                    else {
                        // The control endpoint (enumeration).
                        self.done = Some((code, slot));
                        continue;
                    };
                    if code == CC_SUCCESS || code == CC_SHORT_PACKET {
                        let d = &self.devices[i];
                        let n =
                            (d.max_packet as usize).saturating_sub((status & 0xff_ffff) as usize);
                        self.g.clean_invalidate(d.report_buf.0, n);
                        // SAFETY: the report page of this device; the controller wrote `n` bytes.
                        let data =
                            unsafe { core::slice::from_raw_parts(d.report_buf.0 as *const u8, n) }
                                .to_vec();
                        self.events.push(Event::Report { slot, data });
                        self.queue_report(i);
                    }
                    // An error (a halted endpoint, or "stopped" for a slot just disabled) is not
                    // asked again: a failing endpoint would otherwise interrupt without end.
                }
                TRB_PORT_STATUS_CHANGE => {
                    let port = (param >> 24) as u8;
                    let sc = self.r32(self.portsc(port));
                    // Clear the change bits, without disabling the port (PED is write-1-to-clear).
                    self.w32(
                        self.portsc(port),
                        (sc & !(PORT_PED | PORT_CHANGES)) | (sc & PORT_CHANGES),
                    );
                    if sc & PORT_PRC != 0 {
                        self.reset_done = true;
                    } else {
                        self.events.push(Event::Port {
                            port,
                            connected: sc & PORT_CCS != 0,
                        });
                    }
                }
                _ => {}
            }
        }
    }

    /// A transfer event on a pipe of an `Other` device: what it moved (`Some(None)`: the pipe's,
    /// with no transfer waiting for it: one `cancel` stopped).
    fn pipe_done(&mut self, slot: u8, dci: u8, code: u32, status: u32) -> Option<Option<Event>> {
        let d = self.devices.iter_mut().find(|d| d.slot == slot)?;
        let p = d.pipes.iter_mut().find(|p| p.dci == dci)?;
        let Some(len) = p.busy.take() else {
            return Some(None);
        };
        p.halted |= code == CC_STALL;
        let result = match code {
            CC_SUCCESS | CC_SHORT_PACKET => {
                let n = len.saturating_sub(status & 0xff_ffff);
                let data = if p.address & 0x80 != 0 {
                    self.g.clean_invalidate(p.buf.0, n as usize);
                    // SAFETY: the pipe's buffer page; the controller wrote `n` bytes.
                    unsafe { core::slice::from_raw_parts(p.buf.0 as *const u8, n as usize) }
                        .to_vec()
                } else {
                    Vec::new()
                };
                Ok((n, data))
            }
            c => Err(c),
        };
        Some(Some(Event::Transfer {
            slot,
            endpoint: p.address,
            result,
        }))
    }

    fn pipe(
        &mut self,
        slot: u8,
        endpoint: u8,
    ) -> Result<(&mut Pipe, &mut Option<Ring>, u64), Error> {
        let d = self.devices.iter_mut().find(|d| d.slot == slot);
        let d = d.ok_or(Error::Unsupported)?;
        let p = d.pipes.iter_mut().find(|p| p.address == endpoint);
        Ok((p.ok_or(Error::Unsupported)?, &mut d.ep0, d.ctrl_pa))
    }

    /// Ends the transfer in flight on a pipe (its caller gave up): Stop Endpoint, then the ring's
    /// dequeue pointer moved past it, so the pipe takes new transfers.
    pub fn cancel(&mut self, slot: u8, endpoint: u8, wait: &mut dyn FnMut()) -> Result<(), Error> {
        let (p, _, _) = self.pipe(slot, endpoint)?;
        if p.busy.take().is_none() {
            return Ok(());
        }
        let dci = p.dci as u32;
        let (at, cycle) = (p.ring.pa + (p.ring.next * 16) as u64, p.ring.cycle);
        let target = (slot as u32) << 24 | dci << 16;
        // A halted endpoint (a stall that came meanwhile) is already stopped.
        let _ = self.command(0, TRB_STOP_EP << 10 | target, wait);
        self.command(at | cycle as u64, TRB_SET_TR_DEQUEUE << 10 | target, wait)
            .map(drop)
    }

    /// After a stall: Reset Endpoint, the dequeue pointer past what was left, then
    /// CLEAR_FEATURE(ENDPOINT_HALT) to the device, so both ends start again (USB 2.0 §9.4.1).
    pub fn clear_halt(
        &mut self,
        slot: u8,
        endpoint: u8,
        wait: &mut dyn FnMut(),
    ) -> Result<(), Error> {
        let (p, ep0, ctrl_pa) = self.pipe(slot, endpoint)?;
        if p.busy.is_some() {
            return Err(Error::NoMemory);
        }
        let dci = p.dci as u32;
        let (at, cycle) = (p.ring.pa + (p.ring.next * 16) as u64, p.ring.cycle);
        let mut ep0 = ep0.take().ok_or(Error::Unsupported)?;
        let target = (slot as u32) << 24 | dci << 16;
        let result = self
            .command(0, TRB_RESET_EP << 10 | target, wait)
            .or_else(|e| match e {
                // Context State Error: it was not halted (a clear asked anyway).
                Error::Completion(19, _) => Ok(0),
                e => Err(e),
            })
            .and_then(|_| self.command(at | cycle as u64, TRB_SET_TR_DEQUEUE << 10 | target, wait))
            .and_then(|_| {
                let setup = [0x02, 1, 0, 0, endpoint, 0, 0, 0];
                self.control(&mut ep0, slot, setup, ctrl_pa, wait)
            });
        let (p, ep0_slot, _) = self.pipe(slot, endpoint)?;
        *ep0_slot = Some(ep0);
        if result.is_ok() {
            p.halted = false;
        }
        result
    }

    /// a class request to an interface of the `Other` device in `slot` (USB 2.0
    /// §9.3: `bmRequestType` of type class, recipient interface), such as mass storage's Get
    /// Max LUN or reset: `setup`, then `data` sent (OUT) or filled (IN), at most a page.
    /// Standard requests stay `usb`'s: they could change the device's address or configuration
    /// under it. Returns the bytes of the data stage.
    pub fn class_control(
        &mut self,
        slot: u8,
        setup: [u8; 8],
        data: &mut [u8],
        wait: &mut dyn FnMut(),
    ) -> Result<usize, Error> {
        let len = u16::from_le_bytes([setup[6], setup[7]]) as usize;
        if setup[0] & 0x7f != 0x21 || len > data.len() || len > PAGE {
            return Err(Error::Unsupported);
        }
        let d = self
            .devices
            .iter_mut()
            .find(|d| d.slot == slot && d.class.0 != 3);
        let d = d.ok_or(Error::Unsupported)?;
        let (ctrl, ctrl_pa) = (d.pages[0], d.ctrl_pa);
        let input = setup[0] & 0x80 != 0;
        if !input {
            // SAFETY: the device's control page, which the controller reads only once rung.
            unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), ctrl as *mut u8, len) };
        }
        let mut ep0 = d.ep0.take().ok_or(Error::Unsupported)?;
        let result = self.control(&mut ep0, slot, setup, ctrl_pa, wait);
        if let Some(d) = self.devices.iter_mut().find(|d| d.slot == slot) {
            d.ep0 = Some(ep0);
        }
        result?;
        if input {
            // SAFETY: the control page; the device wrote up to `len` bytes.
            unsafe { core::ptr::copy_nonoverlapping(ctrl as *const u8, data.as_mut_ptr(), len) };
        }
        Ok(len)
    }

    /// Starts a transfer on endpoint `endpoint` (bit 7: IN) of the `Other` device in `slot`:
    /// `out` is sent (OUT), or up to `len` bytes are received (IN). One at a time per endpoint;
    /// it ends with `Event::Transfer`.
    pub fn transfer(
        &mut self,
        slot: u8,
        endpoint: u8,
        out: &[u8],
        len: usize,
    ) -> Result<(), Error> {
        let d = self.devices.iter_mut().find(|d| d.slot == slot);
        let p = d
            .and_then(|d| d.pipes.iter_mut().find(|p| p.address == endpoint))
            .ok_or(Error::Unsupported)?;
        if p.halted {
            return Err(Error::Halted);
        }
        if p.busy.is_some() || len > p.buf_len || out.len() > p.buf_len {
            return Err(Error::NoMemory);
        }
        let len = if endpoint & 0x80 == 0 {
            // SAFETY: the pipe's buffer page, which the controller reads only once rung.
            unsafe { core::ptr::copy_nonoverlapping(out.as_ptr(), p.buf.0 as *mut u8, out.len()) };
            self.g.clean(p.buf.0, out.len());
            out.len()
        } else {
            self.g.clean_invalidate(p.buf.0, len);
            len
        } as u32;
        // Normal TRB: interrupt on completion (bit 5) and on short packets (bit 2).
        p.ring
            .push(p.buf.1, len, TRB_NORMAL << 10 | 1 << 5 | 1 << 2);
        p.busy = Some(len);
        p.ring.flush(self.g);
        let dci = p.dci;
        self.w32(self.db + 4 * slot as usize, dci as u32);
        Ok(())
    }

    /// Waits for the next command completion or control transfer event.
    fn complete(&mut self, step: &'static str, wait: &mut dyn FnMut()) -> Result<u8, Error> {
        for _ in 0..PATIENCE {
            if let Some((code, slot)) = self.done.take() {
                return match code {
                    CC_SUCCESS | CC_SHORT_PACKET => Ok(slot),
                    c => Err(Error::Completion(c, step)),
                };
            }
            wait();
            self.handle_interrupt();
        }
        Err(Error::Timeout(step))
    }

    fn command(&mut self, param: u64, control: u32, wait: &mut dyn FnMut()) -> Result<u8, Error> {
        self.done = None;
        self.cmd.push(param, 0, control);
        self.cmd.flush(self.g);
        self.w32(self.db, 0);
        let step = match (control >> 10) & 0x3f {
            TRB_ENABLE_SLOT => "enable slot",
            TRB_ADDRESS_DEVICE => "address device",
            TRB_EVALUATE_CONTEXT => "evaluate context",
            TRB_CONFIGURE_EP => "configure endpoint",
            _ => "command",
        };
        self.complete(step, wait)
    }

    /// A control transfer on endpoint 0 of `d`: `data` is the transfer buffer (the device's
    /// control page) for `len` bytes, `input` the direction.
    fn control(
        &mut self,
        ep0: &mut Ring,
        slot: u8,
        setup: [u8; 8],
        buf_pa: u64,
        wait: &mut dyn FnMut(),
    ) -> Result<(), Error> {
        let len = u16::from_le_bytes([setup[6], setup[7]]) as u32;
        let input = setup[0] & 0x80 != 0;
        // Setup: immediate data, transfer type 3 (IN data), 2 (OUT data) or 0 (none).
        let trt = match (len, input) {
            (0, _) => 0,
            (_, true) => 3,
            _ => 2,
        };
        ep0.push(
            u64::from_le_bytes(setup),
            8,
            TRB_SETUP << 10 | 1 << 6 | trt << 16,
        );
        if len > 0 {
            ep0.push(buf_pa, len, TRB_DATA << 10 | (input as u32) << 16);
        }
        // Status: the opposite direction of the data, interrupt on completion.
        let status_in = len == 0 || !input;
        ep0.push(0, 0, TRB_STATUS << 10 | (status_in as u32) << 16 | 1 << 5);
        // The data stage's page: in memory for OUT, no line left for IN (ADR-58).
        let va = self.dma_va + (buf_pa - self.dma_pa) as usize;
        if len > 0 && input {
            self.g.clean_invalidate(va, len as usize);
        } else if len > 0 {
            self.g.clean(va, len as usize);
        }
        self.done = None;
        ep0.flush(self.g);
        self.w32(self.db + 4 * slot as usize, 1);
        let step = match (setup[1], setup[3]) {
            (6, 1) => "device descriptor",
            (6, 2) => "configuration descriptor",
            (6, _) => "report descriptor",
            (9, _) => "set configuration",
            (0x0b, _) => "set protocol",
            _ => "control transfer",
        };
        self.complete(step, wait)?;
        if len > 0 && input {
            self.g.clean_invalidate(va, len as usize);
        }
        Ok(())
    }

    /// Resets root port `port` (USB 2 ports need it; USB 3 ports enable themselves) and waits
    /// until it is enabled. A reset puts the device at the default address 0, where VirtualBox
    /// keeps one device per root hub (the last reset; the one before loses its address). So:
    /// reset every port once (the firmware's addresses would clash with ours: VirtualBox uses
    /// slot IDs as addresses), then reset and address one port at a time (`enumerate`).
    pub fn reset_port(&mut self, port: u8, wait: &mut dyn FnMut()) -> Result<(), Error> {
        let at = self.portsc(port);
        let sc = self.r32(at);
        self.reset_done = false;
        self.w32(at, (sc & !(PORT_PED | PORT_CHANGES)) | PORT_PR);
        for _ in 0..PATIENCE {
            if self.reset_done && self.r32(at) & PORT_PED != 0 {
                return Ok(());
            }
            wait();
            self.handle_interrupt();
        }
        Err(Error::Timeout("port reset"))
    }

    /// Makes a usable HID device of what is plugged into root port `port`: slot, address,
    /// descriptors, configuration, boot protocol (keyboards), interrupt-in endpoint. Its
    /// reports arrive as `Event::Report`.
    pub fn enumerate(
        &mut self,
        port: u8,
        wait: &mut dyn FnMut(),
        delay: &mut dyn FnMut(u32),
    ) -> Result<&Device, Error> {
        self.reset_port(port, wait)?;
        // USB 2.0 §7.1.7.3: 10 ms of reset recovery before the first transaction.
        delay(10);
        let speed = self.speed(port);
        let slot = self.command(0, TRB_ENABLE_SLOT << 10, wait)?;
        match self.setup_device(slot, port, speed, wait, delay) {
            Ok(d) => {
                self.devices.push(d);
                if self.devices.last().unwrap().kind != Kind::Other {
                    self.queue_report(self.devices.len() - 1);
                }
                Ok(self.devices.last().unwrap())
            }
            Err(e) => {
                let _ = self.command(0, TRB_DISABLE_SLOT << 10 | (slot as u32) << 24, wait);
                Err(e)
            }
        }
    }

    fn setup_device(
        &mut self,
        slot: u8,
        port: u8,
        speed: u32,
        wait: &mut dyn FnMut(),
        delay: &mut dyn FnMut(u32),
    ) -> Result<Device, Error> {
        let ctx = self.ctx;
        let (_, out_pa) = self.unshadowed(kind::OUTPUT_CONTEXT);
        let (input, input_pa, _, _) = self.shadowed(kind::INPUT_CONTEXT)?;
        let ep0_ring = self.shadowed(kind::TRANSFER_RING)?;
        let (ctrl, ctrl_pa) = self.page()?;
        let int_ring = self.shadowed(kind::TRANSFER_RING)?;
        let report_buf = self.page()?;
        let pages = vec![ctrl, report_buf.0];
        // The objects taken, to give back with the device.
        let objs: Vec<usize> = [out_pa, input_pa, ep0_ring.1, int_ring.1]
            .iter()
            .map(|&pa| self.obj_of((pa - self.control_pa) as usize))
            .collect();
        let mut ep0 = Ring::new(ep0_ring);
        self.set_dcbaa(slot as usize, out_pa);
        // Address Device: slot context and endpoint 0 (control).
        let mps0: u32 = match speed {
            4.. => 512,
            3 => 64,
            _ => 8,
        };
        w32_at(input + 4, 0b11); // add slot and EP0
        let slot_ctx = input + ctx;
        w32_at(slot_ctx, speed << 20 | 1 << 27);
        w32_at(slot_ctx + 4, (port as u32) << 16);
        let ep0_ctx = input + 2 * ctx;
        w32_at(ep0_ctx + 4, 3 << 1 | 4 << 3 | mps0 << 16);
        w32_at(ep0_ctx + 8, ep0.pa as u32 | 1);
        w32_at(ep0_ctx + 12, (ep0.pa >> 32) as u32);
        w32_at(ep0_ctx + 16, 8);
        self.command(
            input_pa,
            TRB_ADDRESS_DEVICE << 10 | (slot as u32) << 24,
            wait,
        )?;
        // USB 2.0 §9.2.6.3: 2 ms of recovery after SET_ADDRESS.
        delay(2);
        // GET_DESCRIPTOR(device), first 8 bytes: the real endpoint 0 packet size.
        let read = |s: &mut Self, ep0: &mut Ring, setup: [u8; 8], wait: &mut dyn FnMut()| {
            s.control(ep0, slot, setup, ctrl_pa, wait)
        };
        read(self, &mut ep0, [0x80, 6, 0, 1, 0, 0, 8, 0], wait)?;
        // SAFETY: the control page; the device wrote 8 bytes.
        let mps = unsafe { read_volatile((ctrl + 7) as *const u8) } as u32;
        if speed < 3 && mps != mps0 && mps != 0 {
            w32_at(input + 4, 0b10); // evaluate EP0
            w32_at(ep0_ctx + 4, 3 << 1 | 4 << 3 | mps << 16);
            self.command(
                input_pa,
                TRB_EVALUATE_CONTEXT << 10 | (slot as u32) << 24,
                wait,
            )?;
        }
        // The whole device descriptor: vendor and product.
        read(self, &mut ep0, [0x80, 6, 0, 1, 0, 0, 18, 0], wait)?;
        // SAFETY: the device wrote 18 bytes into the control page.
        let id = unsafe {
            (
                read_volatile((ctrl + 8) as *const u16),
                read_volatile((ctrl + 10) as *const u16),
            )
        };
        // GET_DESCRIPTOR(configuration), all of it (one page at most).
        read(self, &mut ep0, [0x80, 6, 0, 2, 0, 0, 9, 0], wait)?;
        // SAFETY: the control page; bytes 2-3 are the total length.
        let total = unsafe { read_volatile((ctrl + 2) as *const u16) }.min(PAGE as u16);
        let t = total.to_le_bytes();
        read(self, &mut ep0, [0x80, 6, 0, 2, 0, 0, t[0], t[1]], wait)?;
        // SAFETY: the device wrote `total` bytes.
        let config =
            unsafe { core::slice::from_raw_parts(ctrl as *const u8, total as usize) }.to_vec();
        let interfaces = hid_interfaces(&config);
        self.last_config.clone_from(&config);
        let Some(hid) = parse_config(&config) else {
            let other = parse_other(&config).ok_or(Error::Unsupported)?;
            read(self, &mut ep0, [0x00, 9, other.config, 0, 0, 0, 0, 0], wait)?;
            let (mut pages, mut objs) = (pages, objs);
            let pipes = self.configure_pipes(
                (slot, port, speed),
                (input, input_pa),
                &other.endpoints,
                (&mut pages, &mut objs),
                wait,
            )?;
            return Ok(Device {
                slot,
                port,
                kind: Kind::Other,
                report_descriptor: Vec::new(),
                interval_ms: 0,
                id,
                interfaces,
                class: other.class,
                endpoints: other.endpoints,
                pipes,
                ep0: Some(ep0),
                ctrl_pa,
                dci: 0,
                max_packet: 0,
                int_in: Ring::new(int_ring),
                pages,
                objs,
                report_buf,
            });
        };
        read(self, &mut ep0, [0x00, 9, hid.config, 0, 0, 0, 0, 0], wait)?;
        let iface = hid.interface;
        let mut report_descriptor = Vec::new();
        let kind = if hid.boot_keyboard {
            // SET_PROTOCOL(boot), SET_IDLE(0): a report only when keys change. VirtualBox's
            // keyboard stalls SET_PROTOCOL (it only speaks the boot format anyway); a stall
            // halts endpoint 0, so SET_IDLE is then skipped (endpoint 0 is not used again).
            if read(self, &mut ep0, [0x21, 0x0b, 0, 0, iface, 0, 0, 0], wait).is_ok() {
                let _ = read(self, &mut ep0, [0x21, 0x0a, 0, 0, iface, 0, 0, 0], wait);
            }
            Kind::Keyboard
        } else {
            let len = hid.report_len.min(PAGE as u16).to_le_bytes();
            read(
                self,
                &mut ep0,
                [0x81, 6, 0, 0x22, iface, 0, len[0], len[1]],
                wait,
            )?;
            // SAFETY: the device wrote the report descriptor into the control page.
            report_descriptor =
                unsafe { core::slice::from_raw_parts(ctrl as *const u8, hid.report_len as usize) }
                    .to_vec();
            let _ = read(self, &mut ep0, [0x21, 0x0a, 0, 0, iface, 0, 0, 0], wait);
            Kind::Pointer
        };
        // Configure Endpoint: the interrupt-in endpoint.
        let dci = hid.endpoint * 2 + 1;
        let int_in = Ring::new(int_ring);
        // SAFETY: a fresh input context.
        unsafe { core::ptr::write_bytes(input as *mut u8, 0, PAGE) };
        w32_at(input + 4, 1 | 1 << dci);
        w32_at(slot_ctx, speed << 20 | (dci as u32) << 27);
        w32_at(slot_ctx + 4, (port as u32) << 16);
        let ep = input + (dci as usize + 1) * ctx;
        // Interval: 2^n × 125 µs. Full/low speed devices give ms, faster ones an exponent.
        let interval = if speed >= 3 {
            (hid.interval as u32).clamp(1, 16) - 1
        } else {
            (hid.interval.max(1) as u32 * 8).ilog2()
        };
        let mp = hid.max_packet as u32;
        w32_at(ep, interval << 16);
        w32_at(ep + 4, 3 << 1 | 7 << 3 | mp << 16);
        w32_at(ep + 8, int_in.pa as u32 | 1);
        w32_at(ep + 12, (int_in.pa >> 32) as u32);
        w32_at(ep + 16, mp | mp << 16);
        self.command(input_pa, TRB_CONFIGURE_EP << 10 | (slot as u32) << 24, wait)?;
        let interval_ms = if speed >= 3 {
            (1u32 << interval) / 8
        } else {
            hid.interval as u32
        };
        Ok(Device {
            slot,
            port,
            kind,
            report_descriptor,
            interval_ms: interval_ms.max(1),
            id,
            interfaces,
            class: (3, 0, 0),
            endpoints: Vec::new(),
            pipes: Vec::new(),
            ep0: Some(ep0),
            ctrl_pa,
            dci,
            max_packet: hid.max_packet,
            int_in,
            pages,
            objs,
            report_buf,
        })
    }

    /// Configure Endpoint for an `Other` device: a transfer ring and a buffer page per bulk or
    /// interrupt endpoint (isochronous ones are left out).
    fn configure_pipes(
        &mut self,
        (slot, port, speed): (u8, u8, u32),
        (input, input_pa): (usize, u64),
        endpoints: &[Endpoint],
        (pages, objs): (&mut Vec<usize>, &mut Vec<usize>),
        wait: &mut dyn FnMut(),
    ) -> Result<Vec<Pipe>, Error> {
        let ctx = self.ctx;
        let mut pipes = Vec::new();
        for e in endpoints {
            let n = if e.attributes & 3 == 2 {
                TRANSFER_MAX / PAGE
            } else {
                1
            };
            let ring = self.shadowed(kind::TRANSFER_RING)?;
            objs.push(self.obj_of(ring.2));
            let buf = self.chunk(n)?;
            pages.extend((0..n).map(|k| buf.0 + k * PAGE));
            let dci = (e.address & 0xf) * 2 + (e.address >> 7);
            pipes.push(Pipe {
                address: e.address,
                dci,
                ring: Ring::new(ring),
                buf,
                buf_len: n * PAGE,
                busy: None,
                halted: false,
            });
        }
        let last = pipes.iter().map(|p| p.dci).max().unwrap_or(1);
        // SAFETY: the device's input context page.
        unsafe { core::ptr::write_bytes(input as *mut u8, 0, PAGE) };
        let add = pipes.iter().fold(1u32, |m, p| m | 1 << p.dci);
        w32_at(input + 4, add);
        let slot_ctx = input + ctx;
        w32_at(slot_ctx, speed << 20 | (last as u32) << 27);
        w32_at(slot_ctx + 4, (port as u32) << 16);
        for (p, e) in pipes.iter().zip(endpoints) {
            let ep = input + (p.dci as usize + 1) * ctx;
            let input_dir = e.address & 0x80 != 0;
            let interrupt = e.attributes & 3 == 3;
            // Types: 2 bulk OUT, 6 bulk IN, 3 interrupt OUT, 7 interrupt IN.
            let ty = if interrupt { 3 } else { 2 } | (input_dir as u32) << 2;
            let interval = match (interrupt, speed >= 3) {
                (false, _) => 0,
                (true, true) => (e.interval as u32).clamp(1, 16) - 1,
                (true, false) => (e.interval.max(1) as u32 * 8).ilog2(),
            };
            let mp = e.max_packet as u32 & 0x7ff;
            w32_at(ep, interval << 16);
            w32_at(ep + 4, 3 << 1 | ty << 3 | mp << 16);
            w32_at(ep + 8, p.ring.pa as u32 | 1);
            w32_at(ep + 12, (p.ring.pa >> 32) as u32);
            let esit = if interrupt { mp << 16 } else { 0 };
            w32_at(ep + 16, mp | esit);
        }
        self.command(input_pa, TRB_CONFIGURE_EP << 10 | (slot as u32) << 24, wait)?;
        Ok(pipes)
    }

    /// Asks device `i` for its next report.
    fn queue_report(&mut self, i: usize) {
        let d = &mut self.devices[i];
        // Normal TRB: interrupt on completion (bit 5) and on short packets (bit 2).
        d.int_in.push(
            d.report_buf.1,
            d.max_packet as u32,
            TRB_NORMAL << 10 | 1 << 5 | 1 << 2,
        );
        d.int_in.flush(self.g);
        let (slot, dci) = (d.slot, d.dci);
        self.w32(self.db + 4 * slot as usize, dci as u32);
    }

    /// Test builds (the "bad driver"): a Normal TRB that has the controller write
    /// 64 bytes at physical address `pa` (outside the DMA region) on the first HID device's
    /// interrupt ring, shown through `dmaguard`, which refuses it; this process is ended.
    pub fn attack(&mut self, pa: u64) {
        let g = self.g;
        if let Some(d) = self.devices.iter_mut().find(|d| d.dci != 0) {
            d.int_in.push(pa, 64, TRB_NORMAL << 10 | 1 << 5);
            d.int_in.flush(g);
        }
    }

    /// Forgets the device on `port` (unplugged): its slot is disabled, its pages reused.
    pub fn remove(&mut self, port: u8, wait: &mut dyn FnMut()) {
        while let Some(i) = self.devices.iter().position(|d| d.port == port) {
            let d = self.devices.remove(i);
            let _ = self.command(0, TRB_DISABLE_SLOT << 10 | (d.slot as u32) << 24, wait);
            for va in d.pages {
                self.free_pages.push(va - self.dma_va);
            }
            for k in d.objs {
                self.objs[k].free = true;
            }
        }
    }
}

/// Subclass and protocol of every HID interface in a configuration descriptor.
fn hid_interfaces(c: &[u8]) -> Vec<(u8, u8)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 9 <= c.len() && c[i] >= 2 {
        if c[i + 1] == 4 && c[i + 5] == 3 {
            out.push((c[i + 6], c[i + 7]));
        }
        i += c[i] as usize;
    }
    out
}

/// The first non-HID interface (alternate setting 0) and its bulk and interrupt endpoints.
struct Other {
    config: u8,
    class: (u8, u8, u8),
    endpoints: Vec<Endpoint>,
}

/// At most this many endpoints are configured on one device.
const MAX_PIPES: usize = 4;

fn parse_other(c: &[u8]) -> Option<Other> {
    let config = *c.get(5)?;
    let mut found: Option<Other> = None;
    let mut i = 0;
    while i + 2 <= c.len() {
        let (len, kind) = (c[i] as usize, c[i + 1]);
        if len < 2 || i + len > c.len() {
            break;
        }
        let d = &c[i..i + len];
        match kind {
            // Interface: the first one that is not HID (class 3) nor a hub (9), alternate 0.
            4 if len >= 9 => {
                if found.as_ref().is_some_and(|f| !f.endpoints.is_empty()) {
                    break;
                }
                found = (d[3] == 0 && d[5] != 3 && d[5] != 9).then(|| Other {
                    config,
                    class: (d[5], d[6], d[7]),
                    endpoints: Vec::new(),
                });
            }
            5 if len >= 7 && d[3] & 3 >= 2 => {
                if let Some(o) = found.as_mut().filter(|o| o.endpoints.len() < MAX_PIPES) {
                    o.endpoints.push(Endpoint {
                        address: d[2] & 0x8f,
                        attributes: d[3],
                        max_packet: u16::from_le_bytes([d[4], d[5]]),
                        interval: d[6],
                    });
                }
            }
            _ => {}
        }
        i += len;
    }
    found.filter(|o| !o.endpoints.is_empty() && o.endpoints.iter().all(|e| e.address & 0xf != 0))
}

/// The HID interface found in a configuration descriptor.
struct Hid {
    config: u8,
    interface: u8,
    boot_keyboard: bool,
    report_len: u16,
    endpoint: u8,
    max_packet: u16,
    interval: u8,
}

/// The first HID interface with an interrupt-in endpoint. Keyboards (boot protocol 1) are
/// preferred when a device has several.
fn parse_config(c: &[u8]) -> Option<Hid> {
    let config = *c.get(5)?;
    let mut found: Option<Hid> = None;
    let mut current: Option<Hid> = None;
    let mut i = 0;
    while i + 2 <= c.len() {
        let (len, kind) = (c[i] as usize, c[i + 1]);
        if len < 2 || i + len > c.len() {
            break;
        }
        let d = &c[i..i + len];
        match kind {
            // Interface: class 3 (HID).
            4 if len >= 9 => {
                current = (d[5] == 3).then_some(Hid {
                    config,
                    interface: d[2],
                    boot_keyboard: d[6] == 1 && d[7] == 1,
                    report_len: 0,
                    endpoint: 0,
                    max_packet: 0,
                    interval: 0,
                });
            }
            // HID descriptor: the report descriptor's length.
            0x21 if len >= 9 => {
                if let Some(h) = current.as_mut() {
                    h.report_len = u16::from_le_bytes([d[7], d[8]]);
                }
            }
            // Endpoint: interrupt (3), IN (bit 7).
            5 if len >= 7 && d[3] & 3 == 3 && d[2] & 0x80 != 0 => {
                if let Some(mut h) = current.take() {
                    h.endpoint = d[2] & 0xf;
                    h.max_packet = u16::from_le_bytes([d[4], d[5]]) & 0x7ff;
                    h.interval = d[6];
                    if found
                        .as_ref()
                        .is_none_or(|f| !f.boot_keyboard && h.boot_keyboard)
                    {
                        found = Some(h);
                    }
                }
            }
            _ => {}
        }
        i += len;
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_keyboard_interface_and_endpoint() {
        // QEMU's usb-kbd: configuration, interface (HID boot keyboard), HID, endpoint 1 IN.
        let c = [
            9, 2, 34, 0, 1, 1, 0, 0xa0, 50, //
            9, 4, 0, 0, 1, 3, 1, 1, 0, //
            9, 0x21, 0x11, 1, 0, 1, 0x22, 63, 0, //
            7, 5, 0x81, 3, 8, 0, 7,
        ];
        let h = parse_config(&c).unwrap();
        assert!(h.boot_keyboard);
        assert_eq!(
            (h.config, h.interface, h.endpoint, h.max_packet, h.interval),
            (1, 0, 1, 8, 7)
        );
        assert_eq!(h.report_len, 63);
    }

    #[test]
    fn finds_the_mass_storage_endpoints() {
        // QEMU's usb-storage (high speed): interface 0, class 8 (SCSI, bulk-only), bulk IN 1
        // and bulk OUT 2 of 512 bytes.
        let c = [
            9, 2, 32, 0, 1, 1, 0, 0xc0, 50, //
            9, 4, 0, 0, 2, 8, 6, 0x50, 0, //
            7, 5, 0x81, 2, 0, 2, 0, //
            7, 5, 0x02, 2, 0, 2, 0,
        ];
        assert!(parse_config(&c).is_none());
        let o = parse_other(&c).unwrap();
        assert_eq!((o.config, o.class), (1, (8, 6, 0x50)));
        let eps: Vec<(u8, u8, u16)> = o
            .endpoints
            .iter()
            .map(|e| (e.address, e.attributes, e.max_packet))
            .collect();
        assert_eq!(eps, [(0x81, 2, 512), (0x02, 2, 512)]);
    }

    #[test]
    fn finds_the_rndis_status_endpoint() {
        // QEMU's usb-net, configuration index 0 (RNDIS, value 2): the communication interface
        // with its class descriptors and interrupt IN 1, then the data interface (bulk 2).
        let c = [
            9, 2, 67, 0, 2, 2, 0, 0xc0, 0x32, //
            9, 4, 0, 0, 1, 2, 2, 0xff, 0, //
            5, 0x24, 0, 0x10, 1, //
            5, 0x24, 1, 0, 1, //
            4, 0x24, 2, 0, //
            5, 0x24, 6, 0, 1, //
            7, 5, 0x81, 3, 16, 0, 32, //
            9, 4, 1, 0, 2, 0x0a, 0, 0, 0, //
            7, 5, 0x82, 2, 0x40, 0, 0, //
            7, 5, 0x02, 2, 0x40, 0, 0,
        ];
        let o = parse_other(&c).unwrap();
        assert_eq!((o.config, o.class), (2, (2, 2, 0xff)));
        assert_eq!(o.endpoints.len(), 1);
    }

    #[test]
    fn a_hub_is_not_a_hid_device() {
        let c = [
            9, 2, 25, 0, 1, 1, 0, 0xe0, 0, 9, 4, 0, 0, 1, 9, 0, 0, 0, 7, 5, 0x81, 3, 2, 0, 12,
        ];
        assert!(parse_config(&c).is_none());
        assert!(parse_other(&c).is_none());
    }
}
