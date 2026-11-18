//! The handle protocol (ADR-9): one request shape for every resource, small enough to
//! ride the seL4 IPC fastpath. A handle is an open resource (a console, later a file, pipe or
//! socket). Every server speaks this; each only adds its own `open` and `control` codes.
//!
//! A request is four words, so it fits the four fast message registers (ADR-13): an opcode, a
//! handle, and an offset and length into the client's shared memory region. Bulk data travels
//! through that region, never the IPC buffer.
#![no_std]

/// The five operations every handle supports, plus each server's own `open`.
/// Values are the IPC message label; server-specific `control` sub-codes live in word 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum Op {
    /// Read `len` bytes into the shared region at `offset`. Reply `Response::count` = bytes read.
    Read = 1,
    /// Write `len` bytes from the shared region at `offset`. Reply `count` = bytes written.
    Write = 2,
    /// Metadata into the shared region. Reply `count` = bytes written.
    Stat = 3,
    /// Server-specific control; word 1 is the sub-code. Reply `count` is server-specific.
    Control = 4,
    /// Close the handle. No reply body.
    Close = 5,
    /// Open a resource; the badge's server part selects which. Reply `value` = new handle.
    Open = 6,
}

impl Op {
    pub fn from_label(label: u64) -> Option<Op> {
        Some(match label {
            1 => Op::Read,
            2 => Op::Write,
            3 => Op::Stat,
            4 => Op::Control,
            5 => Op::Close,
            6 => Op::Open,
            _ => return None,
        })
    }
}

/// A request: exactly four words, so `seL4_Call` stays on the fastpath.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Request {
    pub op: Op,
    /// The handle, or for `Control` the sub-code, or for `Open` the resource selector.
    pub handle: u64,
    pub offset: u64,
    pub len: u64,
}

/// Word count of the message body (words 1..=3; the opcode is the IPC label).
pub const REQUEST_WORDS: usize = 3;
// Must stay within the fast message registers (ADR-13). The label carries the opcode.
const _: () = assert!(REQUEST_WORDS <= 4);

impl Request {
    pub fn encode(self) -> (u64, [u64; REQUEST_WORDS]) {
        (self.op as u64, [self.handle, self.offset, self.len])
    }

    /// Decodes `label` + message words; `None` if the label is not a known op (server replies an
    /// error rather than panicking).
    pub fn decode(label: u64, words: [u64; REQUEST_WORDS]) -> Option<Request> {
        Some(Request {
            op: Op::from_label(label)?,
            handle: words[0],
            offset: words[1],
            len: words[2],
        })
    }
}

/// Reply status, carried in the reply's label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum Status {
    Ok = 0,
    BadRequest = 1,
    BadHandle = 2,
    NotPermitted = 3,
    NotFound = 4,
    WouldBlock = 5,
    Closed = 6,
    TooLarge = 7,
    NoMemory = 8,
    // File system.
    Exists = 9,
    NotDir = 10,
    IsDir = 11,
    NotEmpty = 12,
    NoSpace = 13,
    // Network.
    TimedOut = 14,
    Refused = 15,
}

impl Status {
    pub fn from_label(label: u64) -> Status {
        match label {
            0 => Status::Ok,
            2 => Status::BadHandle,
            3 => Status::NotPermitted,
            4 => Status::NotFound,
            5 => Status::WouldBlock,
            6 => Status::Closed,
            7 => Status::TooLarge,
            8 => Status::NoMemory,
            9 => Status::Exists,
            10 => Status::NotDir,
            11 => Status::IsDir,
            12 => Status::NotEmpty,
            13 => Status::NoSpace,
            14 => Status::TimedOut,
            15 => Status::Refused,
            _ => Status::BadRequest,
        }
    }
}

/// A reply: a status and one value (bytes transferred, or a new handle for `Open`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Response {
    pub status: Status,
    pub value: u64,
}

pub const RESPONSE_WORDS: usize = 1;

impl Response {
    pub const fn ok(value: u64) -> Response {
        Response {
            status: Status::Ok,
            value,
        }
    }

    pub const fn err(status: Status) -> Response {
        Response { status, value: 0 }
    }

    pub fn encode(self) -> (u64, [u64; RESPONSE_WORDS]) {
        (self.status as u64, [self.value])
    }

    pub fn decode(label: u64, words: [u64; RESPONSE_WORDS]) -> Response {
        Response {
            status: Status::from_label(label),
            value: words[0],
        }
    }

    pub fn result(self) -> Result<u64, Status> {
        match self.status {
            Status::Ok => Ok(self.value),
            e => Err(e),
        }
    }
}

/// A session badge (ADR-6): the server looks this up, never trusting client-supplied identity.
/// Bits 0-15: the handle; 16-31: the client (its process index); 32-47: the client's user id,
/// set by `init` when it starts the client; 48-55: on `ui`, the client's terminal
///; 56: on `ui`, the desktop session (`BADGE_SESSION`). Bits 62 and 63
/// are `init`'s fault and notification marks.
pub const BADGE_CLIENT_SHIFT: u64 = 16;
pub const BADGE_HANDLE_MASK: u64 = (1 << BADGE_CLIENT_SHIFT) - 1;
pub const BADGE_UID_SHIFT: u64 = 32;
pub const BADGE_TTY_SHIFT: u64 = 48;
/// On `ui`: the program `login` started as the user's desktop session; only it may take the
/// desktop (`ui::DESKTOP`).
pub const BADGE_SESSION: u64 = 1 << 56;

pub const fn badge(client: u64, handle: u64) -> u64 {
    (client << BADGE_CLIENT_SHIFT) | (handle & BADGE_HANDLE_MASK)
}

/// A badge that also carries the client's user id.
pub const fn badge_with_uid(client: u64, handle: u64, uid: u64) -> u64 {
    badge(client, handle) | (uid & 0xffff) << BADGE_UID_SHIFT
}

/// A console badge: user id and terminal too.
pub const fn badge_with_tty(client: u64, handle: u64, uid: u64, tty: u64) -> u64 {
    badge_with_uid(client, handle, uid) | (tty & 0xff) << BADGE_TTY_SHIFT
}

pub const fn badge_session(badge: u64) -> bool {
    badge & BADGE_SESSION != 0
}

pub const fn badge_tty(badge: u64) -> u64 {
    (badge >> BADGE_TTY_SHIFT) & 0xff
}

pub const fn badge_client(badge: u64) -> u64 {
    (badge >> BADGE_CLIENT_SHIFT) & 0xffff
}

pub const fn badge_uid(badge: u64) -> u64 {
    (badge >> BADGE_UID_SHIFT) & 0xffff
}

pub const fn badge_handle(badge: u64) -> u64 {
    badge & BADGE_HANDLE_MASK
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_round_trips() {
        let r = Request {
            op: Op::Read,
            handle: 7,
            offset: 4096,
            len: 512,
        };
        let (label, words) = r.encode();
        assert_eq!(Request::decode(label, words), Some(r));
    }

    #[test]
    fn unknown_op_is_none_not_panic() {
        assert_eq!(Request::decode(0, [0; 3]), None);
        assert_eq!(Request::decode(99, [0; 3]), None);
    }

    #[test]
    fn response_round_trips_and_maps_to_result() {
        assert_eq!(Response::ok(64).result(), Ok(64));
        assert_eq!(
            Response::err(Status::BadHandle).result(),
            Err(Status::BadHandle)
        );
        let (l, w) = Response::ok(42).encode();
        assert_eq!(Response::decode(l, w), Response::ok(42));
        // An unknown status label decodes as BadRequest, never panics.
        assert_eq!(Response::decode(123, [0]).status, Status::BadRequest);
        for s in [
            Status::Exists,
            Status::NotDir,
            Status::IsDir,
            Status::NotEmpty,
            Status::NoSpace,
            Status::TimedOut,
            Status::Refused,
        ] {
            assert_eq!(Status::from_label(s as u64), s);
        }
    }

    #[test]
    fn badge_carries_uid() {
        let b = badge_with_uid(7, 3, 1000);
        assert_eq!(
            (badge_client(b), badge_handle(b), badge_uid(b)),
            (7, 3, 1000)
        );
        assert_eq!(badge_uid(badge(7, 3)), 0);
    }

    #[test]
    fn badge_carries_tty() {
        let b = badge_with_tty(9, 1, 1000, 3);
        assert_eq!(
            (badge_client(b), badge_handle(b), badge_uid(b), badge_tty(b)),
            (9, 1, 1000, 3)
        );
        // The session mark leaves the other fields alone, and stays clear of init's marks.
        let s = b | BADGE_SESSION;
        assert!(badge_session(s) && !badge_session(b));
        assert_eq!(
            (badge_client(s), badge_handle(s), badge_uid(s), badge_tty(s)),
            (9, 1, 1000, 3)
        );
        assert_eq!(BADGE_SESSION & (3 << 62), 0);
    }

    #[test]
    fn badge_splits() {
        let b = badge(1005, 3);
        assert_eq!(badge_client(b), 1005);
        assert_eq!(badge_handle(b), 3);
    }

    /// Fuzz: any label and words decode without panicking, and valid requests round-trip.
    #[test]
    fn decode_never_panics_on_random_input() {
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = || {
            // xorshift64*
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            x.wrapping_mul(0x2545_f491_4f6c_dd1d)
        };
        for _ in 0..200_000 {
            let label = next() % 16;
            let words = [next(), next(), next()];
            if let Some(r) = Request::decode(label, words) {
                assert_eq!(r.encode(), (label, words));
            }
            let _ = Response::decode(next(), [next()]).result();
            let b = next() & 0xffff_ffff_ffff; // client, handle, uid
            assert_eq!(
                badge_with_uid(badge_client(b), badge_handle(b), badge_uid(b)),
                b
            );
        }
    }

    #[test]
    fn request_fits_fastpath() {
        // label + 3 words = 4 registers.
        assert!(REQUEST_WORDS + 1 <= 4);
        assert!(RESPONSE_WORDS + 1 <= 4);
    }
}
