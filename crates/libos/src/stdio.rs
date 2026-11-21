//! Standard streams: fd 0, 1, 2 are the console (`ui`) or a handle to `fs` (a file or
//! a pipe end), as the parent chose at spawn. `print!`, `read_line` and `read_stdin` go through
//! this table.

use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::fmt::{self, Write};

use crate::{Error, Handle, Result};

/// State of a single-threaded program (every program is).
pub(crate) struct Global<T>(UnsafeCell<T>);

// SAFETY: programs have one thread; nothing here is touched from an interrupt or another thread.
unsafe impl<T> Sync for Global<T> {}

impl<T> Global<T> {
    pub const fn new(v: T) -> Self {
        Global(UnsafeCell::new(v))
    }

    #[allow(clippy::mut_from_ref)]
    pub fn get(&self) -> &mut T {
        // SAFETY: single-threaded (above), and callers never keep two of these borrows alive.
        unsafe { &mut *self.0.get() }
    }
}

/// Where a standard stream goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fd {
    Console,
    /// A handle to `fs`.
    Fs(u64),
}

static FDS: Global<[Fd; 3]> = Global::new([Fd::Console; 3]);
/// Bytes read from an `fs` stdin beyond the line `read_line` returned.
static PENDING: Global<Vec<u8>> = Global::new(Vec::new());

pub fn fd(n: usize) -> Fd {
    FDS.get()[n]
}

/// Points fd `n` (0, 1 or 2) elsewhere, e.g. the shell running a built-in with `> file`.
/// Returns what it was.
pub fn set_fd(n: usize, to: Fd) -> Fd {
    core::mem::replace(&mut FDS.get()[n], to)
}

fn console(n: usize) -> Handle {
    Handle::from_slot([abi::CAP_STDIN, abi::CAP_STDOUT, abi::CAP_STDERR][n])
}

pub(crate) fn ui_shm() -> &'static mut [u8] {
    // SAFETY: init maps SHM_UI_SIZE bytes there for every program; programs are single-threaded.
    unsafe { core::slice::from_raw_parts_mut(abi::SHM_UI as *mut u8, abi::SHM_UI_SIZE) }
}

/// Collects formatted text in the stream's session region and writes it in whole requests, so
/// lines from different programs never mix on the console.
struct Writer {
    fd: Fd,
    n: usize,
    len: usize,
    failed: bool,
}

impl Writer {
    fn region(&self) -> &'static mut [u8] {
        match self.fd {
            Fd::Console => ui_shm(),
            Fd::Fs(_) => crate::fs::shm(),
        }
    }

    fn flush(&mut self) {
        if self.len == 0 {
            return;
        }
        let ok = match self.fd {
            Fd::Console => console(self.n).write(0, self.len).is_ok(),
            Fd::Fs(h) => crate::fs::write_region(h, self.len).is_ok(),
        };
        self.failed |= !ok;
        self.len = 0;
    }
}

impl Write for Writer {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let region = self.region();
        for &b in s.as_bytes() {
            if self.len == region.len() {
                self.flush();
            }
            region[self.len] = b;
            self.len += 1;
        }
        Ok(())
    }
}

/// Writes to fd `n`; false if the stream is gone (a pipe whose reader ended).
#[doc(hidden)]
pub fn _print(n: usize, args: fmt::Arguments) -> bool {
    let mut w = Writer {
        fd: fd(n),
        n,
        len: 0,
        failed: false,
    };
    let _ = w.write_fmt(args);
    w.flush();
    !w.failed
}

/// Writes bytes to stdout (binary data, or text already formatted).
pub fn write_stdout(data: &[u8]) -> Result<()> {
    write_fd(1, data)
}

/// Writes bytes to fd `n` (1: stdout, 2: stderr).
pub fn write_fd(n: usize, data: &[u8]) -> Result<()> {
    match fd(n) {
        Fd::Console => {
            for chunk in data.chunks(abi::SHM_UI_SIZE) {
                ui_shm()[..chunk.len()].copy_from_slice(chunk);
                console(n).write(0, chunk.len())?;
            }
            Ok(())
        }
        Fd::Fs(h) => crate::fs::write_handle(h, data),
    }
}

#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => {{ let _ = $crate::stdio::_print(1, format_args!($($arg)*)); }};
}

#[macro_export]
macro_rules! println {
    () => { $crate::print!("\n") };
    ($($arg:tt)*) => {{ let _ = $crate::stdio::_print(1, format_args!("{}\n", format_args!($($arg)*))); }};
}

#[macro_export]
macro_rules! eprintln {
    ($($arg:tt)*) => {{ let _ = $crate::stdio::_print(2, format_args!("{}\n", format_args!($($arg)*))); }};
}

/// Bytes already read from stdin and not yet returned (`poll` counts them as ready).
pub(crate) fn pending() -> bool {
    !PENDING.get().is_empty()
}

/// fd 0, for `poll`.
pub fn stdin() -> crate::Source {
    crate::Source::Stdin
}

/// Reads at least one byte of stdin into `buf`, blocking until some is there; 0 at the end of a
/// file or pipe. On the console, the program must have the focus (and raw mode for single keys).
pub fn read_stdin(buf: &mut [u8]) -> Result<usize> {
    let pending = PENDING.get();
    if !pending.is_empty() {
        let n = buf.len().min(pending.len());
        buf[..n].copy_from_slice(&pending[..n]);
        pending.drain(..n);
        return Ok(n);
    }
    match fd(0) {
        Fd::Console => {
            let n = console(0).read(0, buf.len().min(abi::SHM_UI_SIZE))?;
            buf[..n].copy_from_slice(&ui_shm()[..n]);
            Ok(n)
        }
        Fd::Fs(h) => crate::fs::read_handle(h, buf),
    }
}

/// Reads one line (without the newline) into `buf`. On the console, blocks until Enter while
/// the program has the focus. `Err(Closed)` at the end of a file or pipe.
pub fn read_line(buf: &mut [u8]) -> Result<&str> {
    let n = match fd(0) {
        Fd::Console if PENDING.get().is_empty() => {
            let n = console(0).read(0, buf.len().min(abi::SHM_UI_SIZE))?;
            buf[..n].copy_from_slice(&ui_shm()[..n]);
            n
        }
        _ => {
            // From a file or pipe: read until a newline, keep the rest for next time.
            let mut chunk = [0u8; 512];
            loop {
                let pending = PENDING.get();
                if let Some(i) = pending.iter().position(|&b| b == b'\n') {
                    let n = i.min(buf.len());
                    buf[..n].copy_from_slice(&pending[..n]);
                    pending.drain(..=i);
                    break n;
                }
                let got = match fd(0) {
                    Fd::Fs(h) => crate::fs::read_handle(h, &mut chunk)?,
                    Fd::Console => console(0).read(0, 0).map(|_| 0)?,
                };
                let pending = PENDING.get();
                if got == 0 {
                    if pending.is_empty() {
                        return Err(Error::Closed);
                    }
                    let n = pending.len().min(buf.len());
                    buf[..n].copy_from_slice(&pending[..n]);
                    pending.clear();
                    break n;
                }
                pending.extend_from_slice(&chunk[..got]);
            }
        }
    };
    core::str::from_utf8(&buf[..n]).map_err(|_| Error::BadRequest)
}

/// One pointer event: position on the screen, buttons (bit 0 left, 1 right,
/// 2 middle), wheel steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mouse {
    pub x: u16,
    pub y: u16,
    pub buttons: u8,
    pub wheel: i8,
}

/// Waits for the next pointer event (USB tablet or mouse).
pub fn read_mouse() -> Result<Mouse> {
    let v = console(0).control(abi::ui::MOUSE, 0)?;
    Ok(Mouse {
        x: v as u16,
        y: (v >> 16) as u16,
        buttons: (v >> 32) as u8,
        wheel: (v >> 40) as u8 as i8,
    })
}

/// Raw console input (`true`): every byte as typed, Ctrl+C and escape sequences included, no echo.
/// For programs that edit lines themselves, like the shell and the editor.
pub fn set_raw(raw: bool) -> Result<()> {
    console(0).control(abi::ui::RAW, raw as u64).map(drop)
}

/// Raw mode: typed bytes waiting to be read (never blocks).
pub fn stdin_pending() -> usize {
    console(0).control(abi::ui::PENDING, 0).unwrap_or(0) as usize
}

/// The terminal's size (columns, rows), asked with a cursor position report; (80, 24) if the
/// terminal does not answer within 100 ms. Needs raw mode.
pub fn terminal_size() -> (u16, u16) {
    let _ = write_stdout(b"\x1b7\x1b[999;999H\x1b[6n\x1b8");
    for _ in 0..10 {
        if stdin_pending() >= 6 {
            let mut buf = [0u8; 32];
            let n = read_stdin(&mut buf).unwrap_or(0);
            let text = core::str::from_utf8(&buf[..n]).unwrap_or("");
            // ESC [ rows ; cols R
            if let Some((rows, cols)) = text
                .strip_prefix("\x1b[")
                .and_then(|t| t.split_once('R'))
                .and_then(|(t, _)| t.split_once(';'))
                && let (Ok(r), Ok(c)) = (rows.parse::<u16>(), cols.parse::<u16>())
            {
                return (c.max(20), r.max(5));
            }
            break;
        }
        let _ = crate::sleep(core::time::Duration::from_millis(10));
    }
    (80, 24)
}
