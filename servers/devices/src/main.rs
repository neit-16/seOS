//! `devices`, stage 1: time. `sleep` requests wait in one queue and the earliest
//! deadline is registered with the kernel's shared timer (patch 5, ADR-17): one wake-up at a
//! time, no periodic tick in user space. Wall-clock time comes from the PL031 RTC, read once at
//! start and then advanced with the counter.
#![no_std]
#![no_main]

use abi::NOTIFY_TIMER;
use libos::sys::{seL4_IPCBuffer, seL4_Word};
use server::{Ctx, Handler, Op, Reply, Request, Response, Status, Token};

libos::entry!(main);

const SLEEPERS: usize = abi::CAP_REPLY_COUNT;

struct Devices {
    hz: u64,
    boot_ticks: u64,
    boot_wall: u64,
    sleepers: [Option<(u64, Token)>; SLEEPERS],
}

fn ticks() -> u64 {
    let t: u64;
    // SAFETY: the kernel lets EL0 read the virtual counter.
    unsafe { core::arch::asm!("mrs {}, cntvct_el0", out(reg) t) };
    t
}

impl Devices {
    /// Registers the earliest pending deadline with the kernel, or cancels.
    fn rearm(&self) {
        let next = self.sleepers.iter().flatten().map(|&(d, _)| d).min();
        // SAFETY: init maps the IPC buffer there; devices is single-threaded.
        let ipc = unsafe { &mut *(abi::IPC_BUFFER as *mut seL4_IPCBuffer) };
        usertimer::set_timeout(
            ipc,
            abi::CAP_IRQ_CONTROL as seL4_Word,
            next.unwrap_or(u64::MAX),
            abi::CAP_NOTIFICATION as seL4_Word,
        );
    }
}

impl Handler for Devices {
    fn request(&mut self, ctx: &mut Ctx, _badge: u64, req: Request) -> Reply {
        match (req.op, req.handle) {
            (Op::Control, abi::devices::SLEEP) => {
                let delta = (req.offset as u128 * self.hz as u128 / 1_000_000) as u64;
                if delta == 0 {
                    return Reply::Now(Response::ok(0));
                }
                let (Some(free), Some(token)) =
                    (self.sleepers.iter().position(Option::is_none), ctx.defer())
                else {
                    return Reply::Now(Response::err(Status::WouldBlock));
                };
                self.sleepers[free] = Some((ticks() + delta, token));
                self.rearm();
                Reply::Later
            }
            (Op::Control, abi::devices::WALL_CLOCK) => {
                let since = (ticks() - self.boot_ticks) / self.hz;
                Reply::Now(Response::ok(self.boot_wall + since))
            }
            _ => Reply::Now(Response::err(Status::BadRequest)),
        }
    }

    fn notified(&mut self, ctx: &mut Ctx, bits: u64) {
        if bits & NOTIFY_TIMER == 0 {
            return;
        }
        let now = ticks();
        for s in &mut self.sleepers {
            if let Some((deadline, token)) = *s
                && deadline <= now
            {
                ctx.respond(token, Response::ok(0));
                *s = None;
            }
        }
        self.rearm();
    }
}

fn main(_args: libos::Args) -> i64 {
    let hz: u64;
    // SAFETY: CNTFRQ_EL0 is readable from EL0 whenever the counter is.
    unsafe { core::arch::asm!("mrs {}, cntfrq_el0", out(reg) hz) };
    // SAFETY: init maps the PL031's registers at abi::RTC; RTCDR (offset 0) is the time in seconds.
    let wall = unsafe { core::ptr::read_volatile(abi::RTC as *const u32) } as u64;
    let mut devices = Devices {
        hz,
        boot_ticks: ticks(),
        boot_wall: wall,
        sleepers: [None; SLEEPERS],
    };
    server::run(&mut devices)
}
