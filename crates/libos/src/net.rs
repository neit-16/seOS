//! Sockets: TCP and UDP over the `net` service, which keeps them as handles (ADR-9,
//! `docs/ipc/net.md`). Data moves through the 8 KiB session region with `net`; a socket closes
//! when its value is dropped, and all of a program's sockets close when it ends.

use core::net::{Ipv4Addr, SocketAddrV4};
use core::time::Duration;

use crate::{Error, Handle, Result};

fn net() -> Handle {
    Handle::from_slot(abi::CAP_NET)
}

fn shm() -> &'static mut [u8] {
    // SAFETY: init maps SHM_NET_SIZE bytes there for every program; programs are single-threaded.
    unsafe { core::slice::from_raw_parts_mut(abi::SHM_NET as *mut u8, abi::SHM_NET_SIZE) }
}

fn pack(addr: SocketAddrV4) -> u64 {
    (addr.ip().to_bits() as u64) << 16 | addr.port() as u64
}

fn unpack(v: u64) -> SocketAddrV4 {
    SocketAddrV4::new(Ipv4Addr::from_bits((v >> 16) as u32), v as u16)
}

/// A socket's calls after `net` started again: the new instance does not know its handle.
fn closed(e: Error) -> Error {
    if e == Error::BadHandle {
        Error::Closed
    } else {
        e
    }
}

fn control(code: u64, offset: u64, len: u64) -> Result<u64> {
    net().call(ipc::Op::Control, code, offset, len)
}

fn millis(t: Option<Duration>) -> u64 {
    t.map_or(0, |t| (t.as_millis() as u64).max(1))
}

fn set_timeout(h: u64, t: Option<Duration>) -> Result<()> {
    control(abi::net::SET_TIMEOUT, millis(t), h).map(drop)
}

/// The IPv4 address of `host`: a dotted address as is, otherwise through DNS.
pub fn resolve(host: &str) -> Result<Ipv4Addr> {
    let shm = shm();
    if host.len() > shm.len() {
        return Err(Error::TooLarge);
    }
    shm[..host.len()].copy_from_slice(host.as_bytes());
    control(abi::net::RESOLVE, 0, host.len() as u64).map(|v| Ipv4Addr::from_bits(v as u32))
}

/// A TCP connection.
pub struct TcpStream {
    h: u64,
}

impl TcpStream {
    /// Connects to `addr`, giving up after `timeout` (`None`: 10 s).
    pub fn connect(addr: SocketAddrV4, timeout: Option<Duration>) -> Result<TcpStream> {
        let h = control(abi::net::TCP_CONNECT, pack(addr), millis(timeout))?;
        Ok(TcpStream { h })
    }

    /// Reads what has arrived, waiting for at least one byte; 0 once the peer closed its side.
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        let len = buf.len().min(abi::SHM_NET_SIZE);
        let n = net()
            .call(ipc::Op::Read, self.h, 0, len as u64)
            .map_err(closed)? as usize;
        buf[..n].copy_from_slice(&shm()[..n]);
        Ok(n)
    }

    /// Writes some of `buf` (waiting while the connection's buffer is full); how much.
    pub fn write(&mut self, buf: &[u8]) -> Result<usize> {
        let len = buf.len().min(abi::SHM_NET_SIZE);
        shm()[..len].copy_from_slice(&buf[..len]);
        net()
            .call(ipc::Op::Write, self.h, 0, len as u64)
            .map(|n| n as usize)
            .map_err(closed)
    }

    pub fn write_all(&mut self, mut buf: &[u8]) -> Result<()> {
        while !buf.is_empty() {
            let n = self.write(buf)?;
            buf = &buf[n..];
        }
        Ok(())
    }

    /// Later reads fail with `TimedOut` after `timeout` without data (`None`: wait forever).
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> Result<()> {
        set_timeout(self.h, timeout)
    }
}

impl Drop for TcpStream {
    fn drop(&mut self) {
        let _ = net().call(ipc::Op::Close, self.h, 0, 0);
    }
}

/// A listening TCP port.
pub struct TcpListener {
    h: u64,
}

impl TcpListener {
    /// Listens on `port` (below 1024: root only).
    pub fn bind(port: u16) -> Result<TcpListener> {
        let h = control(abi::net::TCP_LISTEN, port as u64, 0)?;
        Ok(TcpListener { h })
    }

    /// Waits for the next connection; returns it and who connected.
    pub fn accept(&self) -> Result<(TcpStream, SocketAddrV4)> {
        let h = control(abi::net::ACCEPT, 0, self.h)?;
        let peer = u64::from_le_bytes(shm()[..8].try_into().unwrap());
        Ok((TcpStream { h }, unpack(peer)))
    }
}

impl Drop for TcpListener {
    fn drop(&mut self) {
        let _ = net().call(ipc::Op::Close, self.h, 0, 0);
    }
}

/// A UDP socket.
pub struct UdpSocket {
    h: u64,
}

impl UdpSocket {
    /// Binds `port` (0: any free port; below 1024: root only).
    pub fn bind(port: u16) -> Result<UdpSocket> {
        let h = control(abi::net::UDP_BIND, port as u64, 0)?;
        Ok(UdpSocket { h })
    }

    pub fn send_to(&self, buf: &[u8], to: SocketAddrV4) -> Result<usize> {
        if buf.len() > abi::SHM_NET_SIZE {
            return Err(Error::TooLarge);
        }
        shm()[..buf.len()].copy_from_slice(buf);
        control(abi::net::SEND_TO, pack(to), self.h << 32 | buf.len() as u64).map(|n| n as usize)
    }

    /// Waits for a datagram; its length (cut to `buf`) and sender.
    pub fn recv_from(&self, buf: &mut [u8]) -> Result<(usize, SocketAddrV4)> {
        let room = buf.len().min(abi::SHM_NET_SIZE - 8);
        let n = control(abi::net::RECV_FROM, 0, self.h << 32 | room as u64)? as usize;
        let shm = shm();
        buf[..n].copy_from_slice(&shm[8..8 + n]);
        let from = u64::from_le_bytes(shm[..8].try_into().unwrap());
        Ok((n, unpack(from)))
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> Result<()> {
        set_timeout(self.h, timeout)
    }
}

impl Drop for UdpSocket {
    fn drop(&mut self) {
        let _ = net().call(ipc::Op::Close, self.h, 0, 0);
    }
}

/// The network settings and counters (`ifconfig`).
pub(crate) fn info() -> Result<abi::NetInfo> {
    control(abi::net::INFO, 0, 0)?;
    // SAFETY: net wrote a NetInfo at the start of the session region.
    Ok(unsafe { shm().as_ptr().cast::<abi::NetInfo>().read_unaligned() })
}

/// One ICMP echo to `addr`: the round trip (`TimedOut` after 2 s).
pub(crate) fn ping(addr: Ipv4Addr, seq: u16) -> Result<Duration> {
    control(abi::net::PING, addr.to_bits() as u64, seq as u64).map(Duration::from_micros)
}
