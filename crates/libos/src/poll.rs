//! Waiting for several handles at once (ADR-30): sockets, files and pipes, stdin.
//! Each round arms every handle with its server (`poll::ARM`); a server that has nothing yet
//! signals the program's ready notification (`CAP_READY`) once something is, and `devices` does
//! at the timeout. Extra signals only cost another round: every round asks the servers again.

use core::time::Duration;

use crate::stdio::{self, Fd};
use crate::{Handle, Result};

pub use abi::poll::{HUP, READ, WRITE};

/// Something to wait on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// fd 0: the console, or a file or pipe end.
    Stdin,
    /// A handle to `fs` (`fs::File::source`).
    Fs(u64),
    /// A socket (`net::TcpStream::source`, ...).
    Net(u64),
    /// A pseudo-terminal's master (`pty::Pty::source`): readable when its programs printed.
    Pty(u32),
}

/// One entry of [`poll`]: what to wait for, and what is ready once it returns.
#[derive(Clone, Copy, Debug)]
pub struct PollFd {
    pub source: Source,
    /// `READ` and/or `WRITE`.
    pub events: u64,
    /// What is ready: some of `events`, or `HUP` (the other end closed, or the handle failed).
    pub ready: u64,
}

impl PollFd {
    pub fn new(source: Source, events: u64) -> PollFd {
        PollFd {
            source,
            events,
            ready: 0,
        }
    }
}

fn ipc() -> &'static mut sel4_sys::seL4_IPCBuffer {
    // SAFETY: init maps the IPC buffer there; programs are single-threaded.
    unsafe { &mut *(abi::IPC_BUFFER as *mut sel4_sys::seL4_IPCBuffer) }
}

fn arm(source: Source, events: u64) -> Result<u64> {
    match source {
        Source::Net(h) => crate::net::arm(h, events),
        Source::Fs(h) => crate::fs::arm(h, events),
        Source::Pty(t) => crate::pty::arm(t, events),
        Source::Stdin => match stdio::fd(0) {
            Fd::Fs(h) => crate::fs::arm(h, events),
            Fd::Console if stdio::pending() => Ok(READ),
            Fd::Console => Handle::from_slot(abi::CAP_STDIN).control(abi::poll::ARM, events),
        },
    }
}

/// Blocks until a server signals the ready notification (after `Status::Pending`, ADR-50).
/// Not cleared first: a signal sent since the `Pending` reply must not be lost; an older one
/// costs one more round.
pub(crate) fn wait_ready() {
    ipc().seL4_Wait(abi::CAP_READY as sel4_sys::seL4_Word);
}

/// Waits until one of `fds` is ready, or `timeout` passes (`None`: no limit; zero: just look).
/// Returns how many are ready (0: the timeout); each one's `ready` says what.
pub fn poll(fds: &mut [PollFd], timeout: Option<Duration>) -> Result<usize> {
    let deadline = timeout.map(|t| crate::now() + t);
    let mut timer = false;
    loop {
        // Signals left from earlier rounds; anything new arrives after this.
        let (_, badge) = ipc().seL4_Poll(abi::CAP_READY as sel4_sys::seL4_Word);
        // A server started again (`init`): a new `devices` has no deadline of ours.
        if badge & abi::poll::FROM_INIT != 0 {
            timer = false;
        }
        let mut n = 0;
        for fd in fds.iter_mut() {
            // A handle whose server went away is "hung up": reading it says why.
            fd.ready = arm(fd.source, fd.events).unwrap_or(HUP) & (fd.events | HUP);
            n += (fd.ready != 0) as usize;
        }
        if n > 0 {
            return Ok(n);
        }
        if let Some(d) = deadline {
            let now = crate::now();
            if now >= d {
                return Ok(0);
            }
            if !timer {
                let us = ((d - now).as_micros() as u64).max(1);
                crate::devices().control(abi::devices::READY_AT, us)?;
                timer = true;
            }
        }
        let (_, badge) = ipc().seL4_Wait(abi::CAP_READY as sel4_sys::seL4_Word);
        if badge & abi::poll::FROM_INIT != 0 {
            timer = false;
        }
    }
}
