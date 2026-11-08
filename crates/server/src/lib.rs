//! Server framework (ADR-10): one thread, one event loop, no locks, no heap on the
//! request path. The loop waits on the process's endpoint (`CAP_SERVE`); signals on the bound
//! notification (IRQs, timer, log) arrive on the same wait with `NOTIFY_BADGE` set. Requests are
//! answered with `seL4_ReplyRecv` (reply and wait in one system call), or deferred and answered
//! later through a saved reply cap.

#![no_std]

pub use ipc::{Op, Request, Response, Status};
use libos::abi;
use libos::sys::{seL4_IPCBuffer, seL4_MessageInfo, seL4_Word};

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
        let err = ipc_buffer().seL4_CNode_SaveCaller(cnode, slot, abi::CNODE_BITS as u8);
        (err == 0).then(|| {
            self.used |= 1 << i;
            Token(i)
        })
    }

    pub fn respond(&mut self, t: Token, r: Response) {
        let (label, [value]) = r.encode();
        let slot = (abi::CAP_REPLY_FIRST + t.0) as seL4_Word;
        // Sending on a saved reply cap delivers the reply and empties the slot.
        libos::sys::seL4_SendWithMRsWithoutIPCBuffer(
            slot,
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
    let ep = abi::CAP_SERVE as seL4_Word;
    let mut ctx = Ctx { used: 0 };
    let ipc = ipc_buffer();
    let (mut info, mut badge) = ipc.seL4_Recv(ep, ());
    loop {
        let reply = if badge & abi::NOTIFY_BADGE != 0 {
            handler.notified(&mut ctx, badge & !abi::NOTIFY_BADGE);
            None
        } else {
            let words = [ipc.msg[0], ipc.msg[1], ipc.msg[2]];
            match Request::decode(info.get_label(), words) {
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
                ipc.seL4_ReplyRecv(ep, seL4_MessageInfo::new(label, 0, 0, 1), ())
            }
            None => ipc.seL4_Recv(ep, ()),
        };
    }
}
