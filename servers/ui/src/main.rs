//! `ui`, stage 1: the console. Owns the PL011; every program's stdin/stdout/stderr is
//! a handle here. Each write is printed at once, so lines from different programs never mix.
//! Input is line-edited and goes only to the foreground program, which `init` sets in the
//! shared `UiPage` together with its log ring.
#![no_std]
#![no_main]

use core::sync::atomic::Ordering;

use abi::{NOTIFY_IRQ, NOTIFY_LOG, UiPage};
use libos::sys;
use pl011::Pl011;
use server::{Ctx, Handler, Op, Reply, Request, Response, Status, Token};

libos::entry!(main);

/// Typed input not yet read: finished lines end with b'\n', the line being edited follows.
const INPUT: usize = 2048;
const STDIN: u64 = 0;

struct Ui {
    uart: Pl011,
    page: &'static UiPage,
    input: [u8; INPUT],
    len: usize,
    /// Finished lines in `input`.
    lines: usize,
    /// The foreground program's pending read: (badge, token, offset, max length).
    reader: Option<(u64, Token, usize, usize)>,
}

impl Ui {
    fn put(&self, b: u8) {
        if b == b'\n' {
            self.uart.put(b'\r');
        }
        self.uart.put(b);
    }

    fn foreground(&self) -> u64 {
        self.page.foreground.load(Ordering::Acquire) as u64
    }

    fn drain_log(&self) {
        let head = self.page.head.load(Ordering::Acquire);
        let mut tail = self.page.tail.load(Ordering::Relaxed);
        while tail != head {
            self.put(self.page.ring[tail as usize % abi::UI_RING]);
            tail = tail.wrapping_add(1);
        }
        self.page.tail.store(tail, Ordering::Release);
    }

    fn input(&mut self, b: u8) {
        let editing = self.len > 0 && self.input[self.len - 1] != b'\n';
        match b {
            b'\r' | b'\n' if self.len < INPUT => {
                self.input[self.len] = b'\n';
                self.len += 1;
                self.lines += 1;
                self.put(b'\n');
            }
            0x08 | 0x7f if editing => {
                self.len -= 1;
                for c in [0x08, b' ', 0x08] {
                    self.put(c);
                }
            }
            // Keep one byte for the newline that ends the line.
            0x20..=0x7e if self.len + 1 < INPUT => {
                self.input[self.len] = b;
                self.len += 1;
                self.put(b);
            }
            _ => {}
        }
    }

    /// Hands the oldest finished line to the foreground program if it is waiting for one.
    fn deliver(&mut self, ctx: &mut Ctx) {
        let Some((badge, token, offset, max)) = self.reader else {
            return;
        };
        if self.lines == 0 || ipc::badge_client(badge) != self.foreground() {
            return;
        }
        let end = self.input[..self.len]
            .iter()
            .position(|&b| b == b'\n')
            .expect("a finished line");
        let n = end.min(max);
        server::shm(badge)[offset..offset + n].copy_from_slice(&self.input[..n]);
        ctx.respond(token, Response::ok(n as u64));
        self.input.copy_within(end + 1..self.len, 0);
        self.len -= end + 1;
        self.lines -= 1;
        self.reader = None;
    }
}

impl Handler for Ui {
    fn request(&mut self, ctx: &mut Ctx, badge: u64, req: Request) -> Reply {
        let (offset, len) = (req.offset as usize, req.len as usize);
        if offset
            .checked_add(len)
            .is_none_or(|end| end > abi::SESSION_STRIDE)
        {
            return Reply::Now(Response::err(Status::TooLarge));
        }
        let stdin = ipc::badge_handle(badge) == STDIN;
        match req.op {
            Op::Write if !stdin => {
                for &b in &server::shm(badge)[offset..offset + len] {
                    self.put(b);
                }
                Reply::Now(Response::ok(len as u64))
            }
            Op::Read if stdin => {
                if self.reader.is_some() {
                    return Reply::Now(Response::err(Status::WouldBlock));
                }
                let Some(token) = ctx.defer() else {
                    return Reply::Now(Response::err(Status::WouldBlock));
                };
                self.reader = Some((badge, token, offset, len));
                self.deliver(ctx);
                Reply::Later
            }
            _ => Reply::Now(Response::err(Status::BadRequest)),
        }
    }

    fn notified(&mut self, ctx: &mut Ctx, bits: u64) {
        if bits & NOTIFY_LOG != 0 {
            self.drain_log();
        }
        if bits & NOTIFY_IRQ != 0 {
            while let Some(b) = self.uart.get() {
                self.input(b);
            }
            self.uart.clear_rx_irq();
            irq_ack();
        }
        // The foreground may have changed: a waiting reader may now get its line.
        self.deliver(ctx);
    }
}

/// `seL4_IRQHandler_Ack` on the UART's IRQ handler cap (the kernel unmasks it again).
fn irq_ack() {
    // SAFETY: init maps the IPC buffer there; ui is single-threaded.
    let ipc = unsafe { &mut *(abi::IPC_BUFFER as *mut sys::seL4_IPCBuffer) };
    ipc.seL4_IRQHandler_Ack(abi::CAP_IRQ as sys::seL4_Word);
}

fn main(args: libos::Args) -> i64 {
    // SAFETY: init mapped the UART's registers at abi::UART and stopped using them.
    let uart = unsafe { Pl011::new(abi::UART) };
    // init passes "imsc-inverted" when the DTB says the UART's interrupt mask is inverted.
    uart.init(args.iter().any(|a| a == "imsc-inverted"));
    irq_ack();
    // SAFETY: init maps the shared UiPage at abi::UI_PAGE before starting ui.
    let page = unsafe { &*(abi::UI_PAGE as *const UiPage) };
    let mut ui = Ui {
        uart,
        page,
        input: [0; INPUT],
        len: 0,
        lines: 0,
        reader: None,
    };
    ui.drain_log();
    server::run(&mut ui)
}
