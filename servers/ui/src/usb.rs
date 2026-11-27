//! Keyboard and pointer input from the `usb` process (ADR-49; the controller was
//! driven here), read from the `HidPage` both share; and `ui`'s own timers.

use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};

use abi::usb::{EVENTS, KEYS, POINTER};
use usb_hid::Mouse;

pub fn now_us() -> u64 {
    libos::now().as_micros() as u64
}

/// Asks `devices` to signal `ui` (`NOTIFY_TIMER`) in `us` microseconds.
pub fn alarm(us: u64) {
    let devices = libos::Handle::from_slot(abi::CAP_DEVICES);
    let _ = devices.call(ipc::Op::Control, abi::devices::ALARM, us.max(1), 2);
}

fn page() -> &'static abi::HidPage {
    // SAFETY: init maps the HidPage there before starting ui; it is all atomics.
    unsafe { &*(abi::usb::PAGE_AT as *const abi::HidPage) }
}

pub enum Event {
    /// Typed bytes, and when the interrupt behind them came.
    Keys(u64, [u8; 8], usize),
    Pointer(u64, Mouse, (u32, u32)),
}

/// The events `usb` put in the ring since the last call, oldest first.
pub fn take() -> alloc::vec::Vec<Event> {
    let p = page();
    let (head, mut tail) = (p.head.load(Acquire), p.tail.load(Relaxed));
    let mut out = alloc::vec::Vec::new();
    while tail != head {
        let e = &p.events[tail as usize % EVENTS];
        let (at, len, data) = (
            e.at_us.load(Relaxed),
            e.len.load(Relaxed),
            e.data.load(Relaxed),
        );
        match e.kind.load(Relaxed) {
            KEYS => out.push(Event::Keys(at, data.to_le_bytes(), (len as usize).min(8))),
            POINTER => {
                let max = e.max.load(Relaxed);
                let m = Mouse {
                    x: (data >> 32) as u32,
                    y: data as u32,
                    buttons: len as u8,
                    wheel: (len >> 8) as u8 as i8,
                };
                out.push(Event::Pointer(at, m, ((max >> 32) as u32, max as u32)));
            }
            _ => {}
        }
        tail = tail.wrapping_add(1);
    }
    p.tail.store(tail, Release);
    out
}
