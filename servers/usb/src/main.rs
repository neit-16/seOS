//! `usb` (ADR-49): the USB host, a process of its own (it was part of `ui`). It drives
//! the xHCI controller and the HID keyboards and pointers on it, and hands their input to `ui`
//! through the `HidPage` both share (`init`'s, so it outlives either starting again). If `usb`
//! crashes, `init` starts it again; the new one resets the controller and finds the devices.
//!
//! USB pipes. Root's programs connected through `init::USB_CONNECT` list the
//! devices and move data on the bulk and interrupt endpoints of those that are not HID (the
//! keyboards and pointers are `usb`'s own), one transfer at a time per endpoint, through their
//! session (`docs/ipc/usb.md`).
#![no_std]
#![no_main]

extern crate alloc;

mod usb;

use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};

use abi::usb::{EVENTS, KEYS, POINTER};
use libos::sel4::{seL4_IPCBuffer, seL4_Word};
use libos::{eprintln, println};
use server::{Ctx, Handler, Op, Reply, Request, Response, Status};

libos::entry!(main);

fn ipc() -> &'static mut seL4_IPCBuffer {
    // SAFETY: init maps the IPC buffer there; usb is single-threaded.
    unsafe { &mut *(abi::IPC_BUFFER as *mut seL4_IPCBuffer) }
}

fn page() -> &'static abi::HidPage {
    // SAFETY: init maps the HidPage there before starting usb; it is all atomics.
    unsafe { &*(abi::usb::PAGE_AT as *const abi::HidPage) }
}

/// Puts one event in the ring; dropped (and counted) while `ui` is `EVENTS` behind.
fn push(at_us: u64, kind: u32, len: u32, data: u64, max: u64) {
    let p = page();
    let head = p.head.load(Relaxed);
    if head.wrapping_sub(p.tail.load(Acquire)) as usize >= EVENTS {
        p.dropped.fetch_add(1, Relaxed);
        return;
    }
    let e = &p.events[head as usize % EVENTS];
    e.at_us.store(at_us, Relaxed);
    e.kind.store(kind, Relaxed);
    e.len.store(len, Relaxed);
    e.data.store(data, Relaxed);
    e.max.store(max, Relaxed);
    p.head.store(head.wrapping_add(1), Release);
}

/// Typed bytes, eight to an event.
fn push_keys(at_us: u64, bytes: &[u8]) {
    for chunk in bytes.chunks(8) {
        let mut b = [0u8; 8];
        b[..chunk.len()].copy_from_slice(chunk);
        push(at_us, KEYS, chunk.len() as u32, u64::from_le_bytes(b), 0);
    }
}

fn log(line: &str) {
    println!("{line}");
}

/// A client's transfer (ADR-50: no caller is kept waiting): started by its `TRANSFER`, which
/// answered `Pending`; its `result` once it ended, given to the same `TRANSFER` asked again.
/// One per client (programs ask one thing at a time).
struct Job {
    slot: u8,
    endpoint: u8,
    len: usize,
    badge: u64,
    /// When it gives up (µs, `usb::now_us`).
    deadline: Option<u64>,
    result: Option<Response>,
}

impl Job {
    fn client(&self) -> u64 {
        ipc::badge_client(self.badge)
    }

    /// It ended: the client may ask again.
    fn finish(&mut self, r: Response) {
        self.result = Some(r);
        server::ready(self.client());
    }
}

struct Host {
    usb: usb::Usb,
    jobs: alloc::vec::Vec<Job>,
}

/// The caller's session: one transfer's data (only that much is mapped).
fn session(badge: u64) -> &'static mut [u8] {
    &mut server::shm(badge)[..abi::SHM_USB_SIZE]
}

impl Host {
    /// `LIST`: a `DEVICE_LEN`-byte record per device into the session.
    fn list(&self, badge: u64) -> Result<u64, Status> {
        let shm = session(badge);
        let devices = self.usb.devices();
        for (d, r) in devices
            .iter()
            .zip(shm.as_chunks_mut::<{ abi::usb::DEVICE_LEN }>().0)
        {
            r.fill(0);
            let (class, sub, proto) = d.class;
            let n = d.endpoints.len().min(4);
            r[..6].copy_from_slice(&[d.slot, d.port, class, sub, proto, n as u8]);
            r[8..10].copy_from_slice(&d.id.0.to_le_bytes());
            r[10..12].copy_from_slice(&d.id.1.to_le_bytes());
            for (k, e) in d.endpoints.iter().take(4).enumerate() {
                let at = 16 + 4 * k;
                r[at] = e.address;
                r[at + 1] = e.attributes;
                r[at + 2..at + 4].copy_from_slice(&e.max_packet.to_le_bytes());
            }
        }
        Ok(devices.len().min(abi::SHM_USB_SIZE / abi::usb::DEVICE_LEN) as u64)
    }

    /// The pipe `offset` names (slot | endpoint << 8), if the caller may use it now.
    fn pipe(&self, offset: u64) -> Result<(u8, u8), Status> {
        let (slot, endpoint) = (offset as u8, (offset >> 8) as u8);
        let d = self.usb.devices().iter().find(|d| d.slot == slot);
        let d = d.ok_or(Status::NotFound)?;
        if d.kind != xhci::Kind::Other {
            return Err(Status::NotPermitted);
        }
        if !d.endpoints.iter().any(|e| e.address == endpoint) {
            return Err(Status::NotFound);
        }
        let busy = |j: &Job| j.slot == slot && j.endpoint == endpoint && j.result.is_none();
        if self.jobs.iter().any(busy) {
            return Err(Status::WouldBlock);
        }
        Ok((slot, endpoint))
    }

    /// `TRANSFER`: checked and started, answered `Pending`; the same request asked again gets
    /// the result once the transfer ended or its timeout passed. Another request from the
    /// client gives the one before up.
    fn transfer(&mut self, badge: u64, req: Request) -> Response {
        let (len, ms) = (req.len as usize, (req.offset >> 16) as u32);
        let (slot, endpoint) = (req.offset as u8, (req.offset >> 8) as u8);
        let client = ipc::badge_client(badge);
        if let Some(i) = self.jobs.iter().position(|j| j.client() == client) {
            let j = &self.jobs[i];
            if (j.slot, j.endpoint, j.len) == (slot, endpoint, len) {
                return match j.result {
                    Some(r) => {
                        self.jobs.remove(i);
                        r
                    }
                    None => Response::err(Status::Pending),
                };
            }
            let j = self.jobs.remove(i);
            if j.result.is_none() {
                let _ = self.usb.cancel(j.slot, j.endpoint);
            }
        }
        if req.offset >> 48 != 0 {
            return Response::err(Status::BadRequest);
        }
        if len > abi::usb::TRANSFER_MAX {
            return Response::err(Status::TooLarge);
        }
        if let Err(s) = self.pipe(req.offset & 0xffff) {
            return Response::err(s);
        }
        let shm = session(badge);
        let out: &[u8] = if endpoint & 0x80 == 0 {
            &shm[..len]
        } else {
            &[]
        };
        if let Err(e) = self.usb.transfer(slot, endpoint, out, len) {
            return Response::err(status_of(e));
        }
        let deadline = (ms != 0).then(|| usb::now_us() + ms as u64 * 1000);
        if deadline.is_some() {
            usb::alarm(ms as u64 * 1000);
        }
        self.jobs.push(Job {
            slot,
            endpoint,
            len,
            badge,
            deadline,
            result: None,
        });
        Response::err(Status::Pending)
    }

    /// `CONTROL`: at once. The session holds the setup packet, then the data.
    fn class_control(&mut self, badge: u64, slot: u64, len: u64) -> Result<u64, Status> {
        let shm = session(badge);
        let len = len as usize;
        if slot > 0xff || len > abi::usb::CONTROL_MAX || 8 + len > shm.len() {
            return Err(Status::BadRequest);
        }
        let setup: [u8; 8] = shm[..8].try_into().unwrap();
        if u16::from_le_bytes([setup[6], setup[7]]) as usize != len {
            return Err(Status::BadRequest);
        }
        let mut data = alloc::vec![0u8; len];
        data.copy_from_slice(&shm[8..8 + len]);
        let n = self
            .usb
            .class_control(slot as u8, setup, &mut data)
            .map_err(status_of)?;
        session(badge)[8..8 + len].copy_from_slice(&data);
        Ok(n as u64)
    }

    /// `CLEAR_HALT`: at once (a few commands and a control transfer).
    fn clear_halt(&mut self, offset: u64) -> Result<u64, Status> {
        if offset >> 16 != 0 {
            return Err(Status::BadRequest);
        }
        let (slot, endpoint) = self.pipe(offset)?;
        self.usb.clear_halt(slot, endpoint).map_err(status_of)?;
        Ok(0)
    }

    /// What the controller reported (`t0`: when): transfers to their clients, unplugged
    /// devices' clients told `Closed`, keys and pointer events to `ui`.
    fn deliver(&mut self, input: usb::Input, t0: u64) {
        let head = page().head.load(Relaxed);
        for (slot, endpoint, result) in input.transfers {
            let waiting = |j: &&mut Job| j.slot == slot && j.endpoint == endpoint;
            let Some(j) = self
                .jobs
                .iter_mut()
                .filter(|j| j.result.is_none())
                .find(waiting)
            else {
                continue; // given up
            };
            let r = match result {
                Ok((n, data)) => {
                    session(j.badge)[..data.len()].copy_from_slice(&data);
                    Response::ok(n as u64)
                }
                // The class driver decides what next (`CLEAR_HALT` after a stall).
                Err(xhci::CC_STALL) => Response::err(Status::Stalled),
                Err(_) => Response::err(Status::Refused),
            };
            j.finish(r);
        }
        for j in self.jobs.iter_mut().filter(|j| j.result.is_none()) {
            if input.removed.contains(&j.slot) {
                j.finish(Response::err(Status::Closed));
            }
        }
        push_keys(t0, &input.bytes);
        for (m, (mx, my)) in input.mice.into_iter().zip(input.max) {
            let len = m.buttons as u32 | (m.wheel as u8 as u32) << 8;
            let data = (m.x as u64) << 32 | m.y as u64;
            push(t0, POINTER, len, data, (mx as u64) << 32 | my as u64);
        }
        if page().head.load(Relaxed) != head {
            ipc().seL4_Signal(abi::usb::CAP_UI as seL4_Word);
        }
    }

    /// Transfers whose timeout passed: cancelled, their clients told `TimedOut`; the alarm set
    /// for the next one. Run on every signal: a synchronous wait (a device plugged in, a
    /// cancel) may have taken the alarm's.
    fn expire(&mut self) {
        let now = usb::now_us();
        let mut late = alloc::vec::Vec::new();
        for j in self.jobs.iter_mut().filter(|j| j.result.is_none()) {
            if j.deadline.is_some_and(|d| d <= now) {
                late.push((j.slot, j.endpoint));
                j.finish(Response::err(Status::TimedOut));
            }
        }
        for (slot, endpoint) in late {
            if let Err(e) = self.usb.cancel(slot, endpoint) {
                eprintln!("usb: cancelling a transfer on slot {slot}: {e:?}");
            }
        }
        // What the cancels' waits read (other transfers that ended meanwhile).
        let input = self.usb.take_input(&mut log);
        self.deliver(input, now);
        let waiting = self.jobs.iter().filter(|j| j.result.is_none());
        if let Some(next) = waiting.filter_map(|j| j.deadline).min() {
            usb::alarm(next.saturating_sub(usb::now_us()).max(1000));
        }
    }
}

/// A driver error as the caller sees it.
fn status_of(e: xhci::Error) -> Status {
    match e {
        xhci::Error::Halted | xhci::Error::Completion(xhci::CC_STALL, _) => Status::Stalled,
        xhci::Error::NoMemory => Status::WouldBlock,
        xhci::Error::Unsupported => Status::NotFound,
        _ => Status::Refused,
    }
}

impl Handler for Host {
    fn request(&mut self, _ctx: &mut Ctx, badge: u64, req: Request) -> Reply {
        // Root's programs only (and init's services, which run as root).
        if ipc::badge_uid(badge) != 0 {
            return Reply::Now(Response::err(Status::NotPermitted));
        }
        match (req.op, req.handle) {
            (Op::Control, abi::usb::LIST) => Reply::Now(match self.list(badge) {
                Ok(n) => Response::ok(n),
                Err(s) => Response::err(s),
            }),
            (Op::Control, abi::usb::TRANSFER) => Reply::Now(self.transfer(badge, req)),
            (Op::Control, abi::usb::CLEAR_HALT | abi::usb::CONTROL) => {
                let r = if req.handle == abi::usb::CONTROL {
                    self.class_control(badge, req.offset, req.len)
                } else {
                    self.clear_halt(req.offset)
                };
                // What its waits read.
                let input = self.usb.take_input(&mut log);
                self.deliver(input, usb::now_us());
                Reply::Now(match r {
                    Ok(n) => Response::ok(n),
                    Err(s) => Response::err(s),
                })
            }

            _ => Reply::Now(Response::err(Status::BadRequest)),
        }
    }

    fn notified(&mut self, _ctx: &mut Ctx, bits: u64) {
        // Test builds: the "bad driver"; dmaguard refuses, init ends usb.
        if bits & abi::NOTIFY_ATTACK != 0 {
            self.usb.attack(page().attack.load(Acquire));
        }
        // Clients that ended: their transfers are given up, and nothing is written into their
        // sessions, which are gone. Looked at on every signal: a synchronous wait may have
        // taken `NOTIFY_CLIENTS`.
        let ended: [u64; 4] = core::array::from_fn(|k| page().ended[k].swap(0, Acquire));
        let gone = |j: &Job| {
            let c = j.client() as usize;
            ended.get(c / 64).is_some_and(|w| w >> (c % 64) & 1 != 0)
        };
        for i in (0..self.jobs.len()).rev() {
            if gone(&self.jobs[i]) {
                let j = self.jobs.remove(i);
                if j.result.is_none() {
                    let _ = self.usb.cancel(j.slot, j.endpoint);
                }
            }
        }
        if bits & abi::NOTIFY_IRQ != 0 {
            let t0 = usb::now_us();
            let input = self.usb.interrupt(&mut log);
            self.deliver(input, t0);
        }
        let head = page().head.load(Relaxed);
        if bits & abi::NOTIFY_TIMER != 0 {
            let mut bytes = alloc::vec::Vec::new();
            self.usb.tick(&mut bytes);
            push_keys(usb::now_us(), &bytes);
        }
        if page().head.load(Relaxed) != head {
            ipc().seL4_Signal(abi::usb::CAP_UI as seL4_Word);
        }
        self.expire();
    }
}

fn main(args: libos::Args) -> i64 {
    libos::dma::configure(&args);
    let t0 = libos::now();
    let usb = match usb::Usb::start(&mut log) {
        Ok(u) => u,
        Err(e) => {
            eprintln!("usb: {e}");
            // 1 (not a crash): init leaves the restart to svcmgr's backoff.
            return 1;
        }
    };
    // After a crash init starts usb at once: this is how long keys and the pointer were gone
    // (at most 2 s, checked by the tests).
    println!("usb: ready in {} ms", (libos::now() - t0).as_millis());
    server::run_passive(&mut Host {
        usb,
        jobs: alloc::vec::Vec::new(),
    })
}
