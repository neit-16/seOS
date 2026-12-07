//! Server framework (ADR-10): one thread, one event loop, no locks, no heap on the
//! request path. The loop waits on the process's endpoint (`CAP_SERVE`); signals on the bound
//! notification (IRQs, timer, log) arrive on the same wait with `NOTIFY_BADGE` set. Requests are
//! answered with `seL4_ReplyRecv` (reply and wait in one system call), or deferred and answered
//! later through their reply object (MCS): `init` gives each server
//! `CAP_REPLY_COUNT` of them and keeps the originals, so if the server dies it ends the calls
//! still bound to them with `Closed`.

#![no_std]

pub use ipc::{Op, Request, Response, Status};

use libos::abi;
use libos::sel4::{seL4_IPCBuffer, seL4_MessageInfo, seL4_Word};

/// A request whose answer was deferred with [`Ctx::defer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token(usize);

pub enum Reply {
    Now(Response),
    /// Answer later with [`Ctx::respond`]; the caller stays blocked until then.
    Later,
}

/// Reply objects: the one the next request binds its caller to, and those deferred callers
/// hold (`CAP_REPLY_*`).
pub struct Ctx {
    used: u32,
    /// The reply object of the request being handled (and of the next `Recv`).
    current: usize,
}

const _: () = assert!(abi::CAP_REPLY_COUNT <= 32);

fn reply_slot(i: usize) -> seL4_Word {
    (abi::CAP_REPLY_FIRST + i) as seL4_Word
}

impl Ctx {
    /// Keeps the current caller waiting; `None` if every other reply object holds a deferred
    /// caller (answer `WouldBlock` then). Must be called while handling that caller's request.
    pub fn defer(&mut self) -> Option<Token> {
        let held = self.used | 1 << self.current;
        let next = (!held).trailing_zeros() as usize;
        if next >= abi::CAP_REPLY_COUNT {
            return None;
        }
        let t = Token(self.current);
        self.used |= 1 << self.current;
        self.current = next;
        Some(t)
    }

    /// Reply objects a [`Ctx::defer`] could still take.
    pub fn free(&self) -> u32 {
        abi::CAP_REPLY_COUNT as u32 - 1 - self.used.count_ones()
    }

    pub fn respond(&mut self, t: Token, r: Response) {
        let (label, [value]) = r.encode();
        // Sending on a reply object delivers the reply and frees the object.
        libos::sel4::seL4_SendWithMRsWithoutIPCBuffer(
            reply_slot(t.0),
            seL4_MessageInfo::new(label, 0, 0, 1),
            Some(value),
            None,
            None,
            None,
        );
        self.used &= !(1 << t.0);
    }
}

pub trait Handler {
    /// A request from the client and handle named by `badge` (ADR-6: never trust the message
    /// for identity). Malformed messages never get here: the framework answers `BadRequest`.
    fn request(&mut self, ctx: &mut Ctx, badge: u64, req: Request) -> Reply;

    /// Signals on the bound notification (`abi::NOTIFY_*` bits).
    fn notified(&mut self, _ctx: &mut Ctx, _bits: u64) {}
}

/// Wakes `client`'s `libos::poll` (ADR-30): a handle it armed is ready. Harmless if the client
/// is gone (its cap was revoked with it) or never polls.
pub fn ready(client: u64) {
    if let Some(slot) = (client as usize).checked_add(abi::READY_FIRST) {
        ipc_buffer().seL4_Signal(slot as seL4_Word);
    }
}

/// The session region shared with the client whose badge is `badge`.
pub fn shm(badge: u64) -> &'static mut [u8] {
    let client = ipc::badge_client(badge) as usize;
    let at = abi::SESSIONS + client * abi::SESSION_STRIDE;
    // SAFETY: init maps each client's region there before the client can send; the server is
    // single-threaded and only touches it while handling that client.
    unsafe { core::slice::from_raw_parts_mut(at as *mut u8, abi::SESSION_STRIDE) }
}

fn ipc_buffer() -> &'static mut seL4_IPCBuffer {
    // SAFETY: init maps the IPC buffer there; the process is single-threaded.
    unsafe { &mut *(abi::IPC_BUFFER as *mut seL4_IPCBuffer) }
}

/// Runs the server forever.
pub fn run(handler: &mut impl Handler) -> ! {
    serve(handler, false)
}

/// `run` for a passive server (ADR-50): `init` binds its scheduling context to its notification
/// too (`init::PASSIVE`); the kernel takes it off the thread when the thread next waits on its
/// endpoint, so the server never loses it while it runs.
pub fn run_passive(handler: &mut impl Handler) -> ! {
    serve(handler, true)
}

fn serve(handler: &mut impl Handler, passive: bool) -> ! {
    let ep = abi::CAP_SERVE as seL4_Word;
    let mut ctx = Ctx {
        used: 0,
        current: 0,
    };
    // A program has no reply objects until it asks (services have theirs).
    libos::Handle::from_slot(abi::CAP_INIT)
        .control(abi::init::REPLIES, 0)
        .expect("server: no reply objects");
    let ipc = ipc_buffer();
    if passive {
        libos::Handle::from_slot(abi::CAP_INIT)
            .control(abi::init::PASSIVE, 0)
            .expect("server: cannot become passive");
    }
    let (mut info, mut badge) = ipc.seL4_Recv(ep, reply_slot(ctx.current));
    loop {
        let reply = if badge & abi::NOTIFY_BADGE != 0 {
            handler.notified(&mut ctx, badge & !abi::NOTIFY_BADGE);
            None
        } else {
            let words = [ipc.msg[0], ipc.msg[1], ipc.msg[2]];
            // A shorter message leaves stale words (another caller's) in `msg`: refuse it.
            let request = Request::decode(info.get_label(), words)
                .filter(|_| info.get_length() >= ipc::REQUEST_WORDS as u64);
            match request {
                None => Some(Response::err(Status::BadRequest)),
                Some(req) => match handler.request(&mut ctx, badge, req) {
                    Reply::Now(r) => Some(r),
                    Reply::Later => None,
                },
            }
        };
        (info, badge) = match reply {
            Some(r) => {
                let (label, [value]) = r.encode();
                ipc.msg[0] = value;
                let info = seL4_MessageInfo::new(label, 0, 0, 1);
                ipc.seL4_ReplyRecv(ep, info, reply_slot(ctx.current))
            }
            None => ipc.seL4_Recv(ep, reply_slot(ctx.current)),
        };
    }
}
