//! seOS's own calls for WebAssembly programs: WASI Preview 1 has no call that
//! opens a socket, so seOS adds two, in the import module `seos`. What they return is an
//! ordinary descriptor: the standard library's `TcpListener` and `TcpStream` take it over.
//! A program may listen and connect only as its manifest (or `run --net`) allows; otherwise
//! the call fails with `EACCES`.

use std::io;
use std::net::{TcpListener, TcpStream};
use std::os::fd::FromRawFd;

#[link(wasm_import_module = "seos")]
unsafe extern "C" {
    #[link_name = "listen"]
    fn seos_listen(port: u32, fd: *mut u32) -> u16;
    #[link_name = "connect"]
    fn seos_connect(host: *const u8, len: u32, port: u32, fd: *mut u32) -> u16;
}

fn check(errno: u16) -> io::Result<()> {
    match errno {
        0 => Ok(()),
        e => Err(io::Error::from_raw_os_error(e as i32)),
    }
}

/// Listens on TCP `port` (every address of the machine).
pub fn listen(port: u16) -> io::Result<TcpListener> {
    let mut fd = 0;
    // SAFETY: `fd` is valid for the call to write.
    check(unsafe { seos_listen(port as u32, &mut fd) })?;
    // SAFETY: seOS gave this descriptor to this program alone; the listener owns it now.
    Ok(unsafe { TcpListener::from_raw_fd(fd as i32) })
}

/// Connects to `host` (a name or an address) on TCP `port`.
pub fn connect(host: &str, port: u16) -> io::Result<TcpStream> {
    let mut fd = 0;
    // SAFETY: `host` and `fd` are valid for the call.
    check(unsafe { seos_connect(host.as_ptr(), host.len() as u32, port as u32, &mut fd) })?;
    // SAFETY: as in `listen`.
    Ok(unsafe { TcpStream::from_raw_fd(fd as i32) })
}
