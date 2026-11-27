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
use server::{Ctx, Handler, Op, Reply, Request, Response, Status, Token};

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

/// A transfer in flight: device slot, endpoint, the caller waiting, and its badge.
struct Pending {
    slot: u8,
    endpoint: u8,
    token: Token,
    badge: u64,
}

struct Host {
    usb: usb::Usb,
    pending: alloc::vec::Vec<Pending>,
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

    /// `TRANSFER`: checked, started, and answered when it ends (`notified`).
    fn transfer(&mut self, ctx: &mut Ctx, badge: u64, req: Request) -> Reply {
        let (slot, endpoint, len) = (req.offset as u8, (req.offset >> 8) as u8, req.len as usize);
        let refuse = |s| Reply::Now(Response::err(s));
        if req.offset >> 16 != 0 {
            return refuse(Status::BadRequest);
        }
        if len > abi::SHM_USB_SIZE {
            return refuse(Status::TooLarge);
        }
        let Some(d) = self.usb.devices().iter().find(|d| d.slot == slot) else {
            return refuse(Status::NotFound);
        };
        if d.kind != xhci::Kind::Other {
            return refuse(Status::NotPermitted);
        }
        if !d.endpoints.iter().any(|e| e.address == endpoint) {
            return refuse(Status::NotFound);
        }
        if self
            .pending
            .iter()
            .any(|p| p.slot == slot && p.endpoint == endpoint)
        {
            return refuse(Status::WouldBlock);
        }
        let Some(token) = ctx.defer() else {
            return refuse(Status::WouldBlock);
        };
        let shm = session(badge);
        let out: &[u8] = if endpoint & 0x80 == 0 {
            &shm[..len]
        } else {
            &[]
        };
        match self.usb.transfer(slot, endpoint, out, len) {
            Ok(()) => self.pending.push(Pending {
                slot,
                endpoint,
                token,
                badge,
            }),
            Err(_) => ctx.respond(token, Response::err(Status::Refused)),
        }
        Reply::Later
    }
}

impl Handler for Host {
    fn request(&mut self, ctx: &mut Ctx, badge: u64, req: Request) -> Reply {
        // Root's programs only (and init's services, which run as root).
        if ipc::badge_uid(badge) != 0 {
            return Reply::Now(Response::err(Status::NotPermitted));
        }
        match (req.op, req.handle) {
            (Op::Control, abi::usb::LIST) => Reply::Now(match self.list(badge) {
                Ok(n) => Response::ok(n),
                Err(s) => Response::err(s),
            }),
            (Op::Control, abi::usb::TRANSFER) => self.transfer(ctx, badge, req),
            _ => Reply::Now(Response::err(Status::BadRequest)),
        }
    }

    fn notified(&mut self, ctx: &mut Ctx, bits: u64) {
        // Clients that ended: their transfers are answered (to free the reply objects), and
        // nothing is written into their sessions, which are gone.
        if bits & abi::NOTIFY_CLIENTS != 0 {
            let ended: [u64; 4] = core::array::from_fn(|k| page().ended[k].swap(0, Acquire));
            self.pending.retain(|p| {
                let c = ipc::badge_client(p.badge) as usize;
                let gone = ended.get(c / 64).is_some_and(|w| w >> (c % 64) & 1 != 0);
                if gone {
                    ctx.respond(p.token, Response::err(Status::Closed));
                }
                !gone
            });
        }
        let head = page().head.load(Relaxed);
        if bits & abi::NOTIFY_IRQ != 0 {
            let t0 = usb::now_us();
            let input = self.usb.interrupt(&mut log);
            for (slot, endpoint, result) in input.transfers {
                let Some(i) = self
                    .pending
                    .iter()
                    .position(|p| p.slot == slot && p.endpoint == endpoint)
                else {
                    continue; // its caller ended
                };
                let p = self.pending.remove(i);
                let r = match result {
                    Ok((n, data)) => {
                        session(p.badge)[..data.len()].copy_from_slice(&data);
                        Response::ok(n as u64)
                    }
                    // A stall or another USB error: the class driver decides what next.
                    Err(_) => Response::err(Status::Refused),
                };
                ctx.respond(p.token, r);
            }
            self.pending.retain(|p| {
                let gone = input.removed.contains(&p.slot);
                if gone {
                    ctx.respond(p.token, Response::err(Status::Closed));
                }
                !gone
            });
            push_keys(t0, &input.bytes);
            for (m, (mx, my)) in input.mice.into_iter().zip(input.max) {
                let len = m.buttons as u32 | (m.wheel as u8 as u32) << 8;
                let data = (m.x as u64) << 32 | m.y as u64;
                push(t0, POINTER, len, data, (mx as u64) << 32 | my as u64);
            }
        }
        if bits & abi::NOTIFY_TIMER != 0 {
            let mut bytes = alloc::vec::Vec::new();
            self.usb.tick(&mut bytes);
            push_keys(usb::now_us(), &bytes);
        }
        if page().head.load(Relaxed) != head {
            ipc().seL4_Signal(abi::usb::CAP_UI as seL4_Word);
        }
    }
}

fn main(_args: libos::Args) -> i64 {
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
    server::run(&mut Host {
        usb,
        pending: alloc::vec::Vec::new(),
    })
}
