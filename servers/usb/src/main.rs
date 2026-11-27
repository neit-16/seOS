//! `usb` (ADR-49): the USB host, a process of its own (it was part of `ui`). It drives
//! the xHCI controller and the HID keyboards and pointers on it, and hands their input to `ui`
//! through the `HidPage` both share (`init`'s, so it outlives either starting again). If `usb`
//! crashes, `init` starts it again; the new one resets the controller and finds the devices.
#![no_std]
#![no_main]

extern crate alloc;

mod usb;

use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};

use abi::usb::{EVENTS, KEYS, POINTER};
use libos::sel4::{seL4_IPCBuffer, seL4_Word};
use libos::{eprintln, println};
use server::{Ctx, Handler, Reply, Request, Response, Status};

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

struct Host {
    usb: usb::Usb,
}

impl Handler for Host {
    /// No clients yet (the USB pipe interface is).
    fn request(&mut self, _ctx: &mut Ctx, _badge: u64, _req: Request) -> Reply {
        Reply::Now(Response::err(Status::BadRequest))
    }

    fn notified(&mut self, _ctx: &mut Ctx, bits: u64) {
        let head = page().head.load(Relaxed);
        if bits & abi::NOTIFY_IRQ != 0 {
            let t0 = usb::now_us();
            let input = self.usb.interrupt(&mut log);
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
    server::run(&mut Host { usb })
}
