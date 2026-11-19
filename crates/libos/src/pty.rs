//! Pseudo-terminals (ADR-33): a terminal with no window, whose master side (this
//! program) types into it and reads what its programs print. `sshd` gives each session one.

use crate::poll::Source;
use crate::stdio::ui_shm;
use crate::{Handle, Result};

fn stdin() -> Handle {
    Handle::from_slot(abi::CAP_STDIN)
}

/// A pseudo-terminal; closed when dropped (its programs' reads and writes fail then).
pub struct Pty {
    tty: u32,
}

impl Pty {
    /// A new one whose programs run as `uid` (only root may name another user).
    pub fn open(uid: u32) -> Result<Pty> {
        let tty = stdin().control(abi::ui::PTY_OPEN, uid as u64)?;
        Ok(Pty { tty: tty as u32 })
    }

    /// Its number, for `Command::tty`.
    pub fn tty(&self) -> u32 {
        self.tty
    }

    /// Types `data` into it; how much was taken.
    pub fn write(&self, data: &[u8]) -> Result<usize> {
        let n = data.len().min(abi::SHM_UI_SIZE);
        ui_shm()[..n].copy_from_slice(&data[..n]);
        stdin()
            .call(
                ipc::Op::Control,
                abi::ui::PTY_WRITE,
                self.tty as u64,
                n as u64,
            )
            .map(|n| n as usize)
    }

    /// What its programs printed; `WouldBlock` if nothing yet (wait with `poll`).
    pub fn read(&self, buf: &mut [u8]) -> Result<usize> {
        let room = buf.len().min(abi::SHM_UI_SIZE);
        let n = stdin().call(
            ipc::Op::Control,
            abi::ui::PTY_READ,
            self.tty as u64,
            room as u64,
        )? as usize;
        buf[..n].copy_from_slice(&ui_shm()[..n]);
        Ok(n)
    }

    /// For `poll`: readable when its programs printed something.
    pub fn source(&self) -> Source {
        Source::Pty(self.tty)
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        let _ = stdin().control(abi::ui::PTY_CLOSE, self.tty as u64);
    }
}

pub(crate) fn arm(tty: u32, events: u64) -> Result<u64> {
    stdin().call(ipc::Op::Control, abi::ui::PTY_ARM, tty as u64, events)
}
