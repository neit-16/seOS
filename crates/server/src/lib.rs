//! Server framework (ADR-10): one thread, one event loop, no locks, no heap on the
//! request path. The loop waits on the process's endpoint (`CAP_SERVE`); signals on the bound
//! notification (IRQs, timer, log) arrive on the same wait with `NOTIFY_BADGE` set. Requests are
//! answered with `seL4_ReplyRecv` (reply and wait in one system call), or deferred and answered
//! later through a saved reply cap.

#![no_std]

use core::sync::atomic::Ordering;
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

/// Deferred replies: a slot per waiting caller (`CAP_REPLY_*`).
pub struct Ctx {
    used: u32,
    /// The client index waiting in each reply slot.
    clients: [u64; abi::CAP_REPLY_COUNT],
    /// The client whose request is being handled.
    client: u64,
    /// Where `init` reads who this server owes a reply, should it die.
    waiting: Option<&'static abi::Waiting>,
}

const _: () = assert!(abi::CAP_REPLY_COUNT <= 32);

impl Ctx {
    /// Keeps the current caller waiting; `None` if all reply slots are in use (answer
    /// `WouldBlock` then). Must be called while handling that caller's request.
    pub fn defer(&mut self) -> Option<Token> {
        let i = (!self.used).trailing_zeros() as usize;
        if i >= abi::CAP_REPLY_COUNT {
            return None;
        }
        let slot = (abi::CAP_REPLY_FIRST + i) as seL4_Word;
        let cnode = abi::CAP_CNODE as seL4_Word;
        let err = ipc_buffer().seL4_CNode_SaveCaller(cnode, slot, abi::SERVER_CNODE_BITS as u8);
        (err == 0).then(|| {
            self.used |= 1 << i;
            self.clients[i] = self.client;
            if let Some(w) = self.waiting {
                w.set(self.client, true);
            }
            Token(i)
        })
    }

    pub fn respond(&mut self, t: Token, r: Response) {
        let (label, [value]) = r.encode();
        let slot = (abi::CAP_REPLY_FIRST + t.0) as seL4_Word;
        // Sending on a saved reply cap delivers the reply and empties the slot.
        libos::sel4::seL4_SendWithMRsWithoutIPCBuffer(
            slot,
            seL4_MessageInfo::new(label, 0, 0, 1),
            Some(value),
            None,
            None,
            None,
        );
        self.used &= !(1 << t.0);
        if let Some(w) = self.waiting {
            let client = self.clients[t.0];
            // Another slot may hold a second call of the same client.
            if !(0..abi::CAP_REPLY_COUNT)
                .any(|i| self.used & (1 << i) != 0 && self.clients[i] == client)
            {
                w.set(client, false);
            }
        }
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
    run_owing(handler, None)
}

/// Runs the server forever, publishing in `waiting` the caller being handled and the callers
/// owed a deferred reply: if the server dies, `init` ends those calls with `Closed`.
pub fn run_owing(handler: &mut impl Handler, waiting: Option<&'static abi::Waiting>) -> ! {
    let ep = abi::CAP_SERVE as seL4_Word;
    let mut ctx = Ctx {
        used: 0,
        clients: [0; abi::CAP_REPLY_COUNT],
        client: 0,
        waiting,
    };
    let ipc = ipc_buffer();
    let (mut info, mut badge) = ipc.seL4_Recv(ep, ());
    loop {
        let reply = if badge & abi::NOTIFY_BADGE != 0 {
            handler.notified(&mut ctx, badge & !abi::NOTIFY_BADGE);
            None
        } else {
            let words = [ipc.msg[0], ipc.msg[1], ipc.msg[2]];
            ctx.client = ipc::badge_client(badge);
            let current = waiting.map(|w| &w.current);
            if let Some(c) = current {
                c.store(ctx.client + 1, Ordering::Release);
            }
            // A shorter message leaves stale words (another caller's) in `msg`: refuse it.
            let request = Request::decode(info.get_label(), words)
                .filter(|_| info.get_length() >= ipc::REQUEST_WORDS as u64);
            let reply = match request {
                None => Some(Response::err(Status::BadRequest)),
                Some(req) => match handler.request(&mut ctx, badge, req) {
                    Reply::Now(r) => Some(r),
                    Reply::Later => None,
                },
            };
            if let Some(c) = current {
                c.store(0, Ordering::Release);
            }
            reply
        };
        (info, badge) = match reply {
            Some(r) => {
                let (label, [value]) = r.encode();
                ipc.msg[0] = value;
                ipc.seL4_ReplyRecv(ep, seL4_MessageInfo::new(label, 0, 0, 1), ())
            }
            None => ipc.seL4_Recv(ep, ()),
        };
    }
}
