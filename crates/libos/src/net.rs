//! Sockets: TCP and UDP over the `net` service, which keeps them as handles
//! (ADR-9, `docs/ipc/net.md`). Data and addresses move through the 8 KiB session region with
//! `net`; a socket closes when its value is dropped, and all of a program's sockets close when
//! it ends. Sockets can be waited on together with other handles (`crate::poll`).

use core::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use core::time::Duration;

use abi::SockAddr;

use crate::{Error, Handle, Result};

fn net() -> Handle {
    Handle::from_slot(abi::CAP_NET)
}

fn shm() -> &'static mut [u8] {
    // SAFETY: init maps SHM_NET_SIZE bytes there for every program; programs are single-threaded.
    unsafe { core::slice::from_raw_parts_mut(abi::SHM_NET as *mut u8, abi::SHM_NET_SIZE) }
}

pub(crate) fn to_raw(a: SocketAddr) -> SockAddr {
    let mut raw = SockAddr {
        port: a.port(),
        ..SockAddr::default()
    };
    match a.ip() {
        IpAddr::V4(v4) => {
            raw.family = 4;
            raw.addr[..4].copy_from_slice(&v4.octets());
        }
        IpAddr::V6(v6) => {
            raw.family = 6;
            raw.addr = v6.octets();
        }
    }
    raw
}

pub(crate) fn from_raw(raw: SockAddr) -> SocketAddr {
    let ip = if raw.family == 6 {
        IpAddr::V6(Ipv6Addr::from(raw.addr))
    } else {
        IpAddr::V4(Ipv4Addr::new(
            raw.addr[0],
            raw.addr[1],
            raw.addr[2],
            raw.addr[3],
        ))
    };
    SocketAddr::new(ip, raw.port)
}

fn put_addr(a: SocketAddr) {
    let raw = to_raw(a);
    // SAFETY: SockAddr is plain repr(C) data; the region is larger.
    unsafe { shm().as_mut_ptr().cast::<SockAddr>().write_unaligned(raw) }
}

fn get_addr(at: usize) -> SocketAddr {
    // SAFETY: as above; `net` wrote a SockAddr there.
    from_raw(unsafe { shm().as_ptr().add(at).cast::<SockAddr>().read_unaligned() })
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

fn set_option(h: u64, option: u64, value: u64) -> Result<()> {
    control(abi::net::SET_OPTION, value, option << 32 | h).map(drop)
}

/// The addresses `/etc/hosts` gives `host` (lines `address name alias...`, `#` comments;
///), as on Linux before DNS.
fn from_hosts(host: &str) -> alloc::vec::Vec<IpAddr> {
    let text = crate::fs::read_to_string("/etc/hosts").unwrap_or_default();
    text.lines()
        .filter_map(|l| {
            let mut words = l.split('#').next()?.split_whitespace();
            let ip = words.next()?.parse::<IpAddr>().ok()?;
            words.any(|w| w.eq_ignore_ascii_case(host)).then_some(ip)
        })
        .collect()
}

/// The IP addresses of `host`: an address as is, `localhost`, `/etc/hosts`, otherwise through
/// `net`'s resolver (DNS, mDNS for `.local`).
pub fn resolve_all(host: &str) -> Result<alloc::vec::Vec<IpAddr>> {
    if let Ok(ip) = host
        .trim_matches(|c| c == '[' || c == ']')
        .parse::<IpAddr>()
    {
        return Ok(alloc::vec![ip]);
    }
    if host.eq_ignore_ascii_case("localhost") {
        return Ok(alloc::vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]);
    }
    let listed = from_hosts(host);
    if !listed.is_empty() {
        return Ok(listed);
    }
    let shm = shm();
    if host.len() > shm.len() {
        return Err(Error::TooLarge);
    }
    shm[..host.len()].copy_from_slice(host.as_bytes());
    let n = control(abi::net::RESOLVE, 0, host.len() as u64)? as usize;
    let size = core::mem::size_of::<SockAddr>();
    Ok((0..n.min(shm.len() / size))
        .map(|i| get_addr(i * size).ip())
        .collect())
}

/// The first IP address of `host` (see [`resolve_all`]).
pub fn resolve(host: &str) -> Result<IpAddr> {
    resolve_all(host)?.first().copied().ok_or(Error::NotFound)
}

/// What a socket is in `ss` (`net::SOCKETS`).
pub fn sockets(out: &mut [abi::SockInfo]) -> Result<usize> {
    let n = control(abi::net::SOCKETS, 0, 0)? as usize;
    let records = shm().as_ptr().cast::<abi::SockInfo>();
    for (i, slot) in out.iter_mut().take(n).enumerate() {
        // SAFETY: net wrote `n` records; read unaligned, they are plain data.
        *slot = unsafe { records.add(i).read_unaligned() };
    }
    Ok(n.min(out.len()))
}

/// The address in a `SockInfo` (`ss`).
pub fn sock_addr(raw: SockAddr) -> SocketAddr {
    from_raw(raw)
}

/// How to end one side of a connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shutdown {
    Read,
    Write,
    Both,
}

/// Calls shared by all kinds of socket.
macro_rules! common {
    () => {
        /// `true`: calls that would wait fail with `WouldBlock` instead (use with `poll`).
        pub fn set_nonblocking(&self, on: bool) -> Result<()> {
            set_option(self.h, abi::net::opt::NONBLOCK, on as u64)
        }

        pub fn local_addr(&self) -> Result<SocketAddr> {
            control(abi::net::LOCAL_ADDR, 0, self.h)?;
            Ok(get_addr(0))
        }

        /// For `crate::poll`.
        pub fn source(&self) -> crate::Source {
            crate::Source::Net(self.h)
        }
    };
}

/// A TCP connection.
pub struct TcpStream {
    h: u64,
}

impl TcpStream {
    /// Connects to `addr`, giving up after `timeout` (`None`: 10 s).
    pub fn connect(addr: SocketAddr, timeout: Option<Duration>) -> Result<TcpStream> {
        put_addr(addr);
        let h = control(abi::net::TCP_CONNECT, 0, millis(timeout))?;
        Ok(TcpStream { h })
    }

    /// `connect`, again while `net` is starting again (a crash): up to
    /// `tries` times, 100 ms then twice as long between them (at most 2 s).
    pub fn connect_retry(
        addr: SocketAddr,
        timeout: Option<Duration>,
        tries: u32,
    ) -> Result<TcpStream> {
        let mut wait = Duration::from_millis(100);
        let mut last = Error::Closed;
        for _ in 0..tries.max(1) {
            match Self::connect(addr, timeout) {
                Ok(s) => return Ok(s),
                // What a restarting net answers; a refusal or timeout is the peer's.
                Err(e @ (Error::Closed | Error::BadHandle | Error::NotFound)) => last = e,
                Err(e) => return Err(e),
            }
            let _ = crate::sleep(wait);
            wait = (wait * 2).min(Duration::from_secs(2));
        }
        Err(last)
    }

    /// Connects to `host:port`: `net` tries its addresses (IPv6 first when it has a route
    /// for it), the next 250 ms after the last started; the first to connect wins (RFC 8305).
    pub fn connect_host(host: &str, port: u16, timeout: Option<Duration>) -> Result<TcpStream> {
        let ips = resolve_all(host)?;
        let size = core::mem::size_of::<SockAddr>();
        let n = ips.len().min(8);
        for (i, ip) in ips.iter().take(n).enumerate() {
            let raw = to_raw(SocketAddr::new(*ip, port));
            // SAFETY: SockAddr is plain repr(C) data; 8 of them fit in the region.
            unsafe {
                shm()
                    .as_mut_ptr()
                    .add(i * size)
                    .cast::<SockAddr>()
                    .write_unaligned(raw)
            };
        }
        let h = control(abi::net::TCP_CONNECT, n as u64, millis(timeout))?;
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
        control(abi::net::SET_TIMEOUT, millis(timeout), self.h).map(drop)
    }

    pub fn peer_addr(&self) -> Result<SocketAddr> {
        control(abi::net::PEER_ADDR, 0, self.h)?;
        Ok(get_addr(0))
    }

    /// `Write`: sends the end of data (FIN), reading goes on; `Read`: later reads return 0.
    pub fn shutdown(&self, how: Shutdown) -> Result<()> {
        let how = match how {
            Shutdown::Read => abi::net::shut::READ,
            Shutdown::Write => abi::net::shut::WRITE,
            Shutdown::Both => abi::net::shut::BOTH,
        };
        control(abi::net::SHUTDOWN, how, self.h).map(drop)
    }

    /// `true`: small writes go out at once (no Nagle).
    pub fn set_nodelay(&self, on: bool) -> Result<()> {
        set_option(self.h, abi::net::opt::NODELAY, on as u64)
    }

    /// Probes an idle connection every `interval` (`None`: never).
    pub fn set_keepalive(&self, interval: Option<Duration>) -> Result<()> {
        set_option(self.h, abi::net::opt::KEEPALIVE, millis(interval))
    }

    common!();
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
    /// Listens on `port` (below 1024: root only), on every address.
    pub fn bind(port: u16) -> Result<TcpListener> {
        let h = control(abi::net::TCP_LISTEN, port as u64, 0)?;
        Ok(TcpListener { h })
    }

    /// Waits for the next connection; returns it and who connected.
    pub fn accept(&self) -> Result<(TcpStream, SocketAddr)> {
        let h = control(abi::net::ACCEPT, 0, self.h)?;
        Ok((TcpStream { h }, get_addr(0)))
    }

    /// Later accepts fail with `TimedOut` after `timeout` (`None`: wait forever).
    pub fn set_timeout(&self, timeout: Option<Duration>) -> Result<()> {
        control(abi::net::SET_TIMEOUT, millis(timeout), self.h).map(drop)
    }

    common!();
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

    pub fn send_to(&self, buf: &[u8], to: SocketAddr) -> Result<usize> {
        if buf.len() > abi::SHM_NET_SIZE - abi::net::DATA {
            return Err(Error::TooLarge);
        }
        put_addr(to);
        shm()[abi::net::DATA..abi::net::DATA + buf.len()].copy_from_slice(buf);
        control(abi::net::SEND_TO, 0, self.h << 32 | buf.len() as u64).map(|n| n as usize)
    }

    /// Waits for a datagram; its length (cut to `buf`) and sender.
    pub fn recv_from(&self, buf: &mut [u8]) -> Result<(usize, SocketAddr)> {
        let room = buf.len().min(abi::SHM_NET_SIZE - abi::net::DATA);
        let n = control(abi::net::RECV_FROM, 0, self.h << 32 | room as u64)? as usize;
        buf[..n].copy_from_slice(&shm()[abi::net::DATA..abi::net::DATA + n]);
        Ok((n, get_addr(0)))
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> Result<()> {
        control(abi::net::SET_TIMEOUT, millis(timeout), self.h).map(drop)
    }

    common!();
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

/// One echo to `addr`: the round trip (`TimedOut` after 2 s).
pub(crate) fn ping(addr: IpAddr, seq: u16, size: usize, ttl: Option<u8>) -> Result<Duration> {
    put_addr(SocketAddr::new(addr, 0));
    let len = seq as u64 | (size as u64 & 0xffff) << 16 | (ttl.unwrap_or(0) as u64) << 32;
    control(abi::net::PING, 0, len).map(Duration::from_micros)
}

/// Records `net` writes from session offset 0 (`n` of them).
fn records<T: Copy>(n: usize, out: &mut [T]) -> usize {
    let at = shm().as_ptr().cast::<T>();
    for (i, slot) in out.iter_mut().take(n).enumerate() {
        // SAFETY: net wrote `n` records; read unaligned, they are plain data.
        *slot = unsafe { at.add(i).read_unaligned() };
    }
    n.min(out.len())
}

pub(crate) fn interfaces(out: &mut [abi::IfInfo]) -> Result<usize> {
    Ok(records(control(abi::net::IFACES, 0, 0)? as usize, out))
}

pub(crate) fn routes(out: &mut [abi::RouteInfo]) -> Result<usize> {
    Ok(records(control(abi::net::ROUTES, 0, 0)? as usize, out))
}

pub(crate) fn neighbours(out: &mut [abi::NeighInfo]) -> Result<usize> {
    Ok(records(control(abi::net::NEIGH, 0, 0)? as usize, out))
}

/// `ip addr add|del`: `addr` with `prefix` bits.
pub(crate) fn addr(add: bool, addr: IpAddr, prefix: u8) -> Result<()> {
    put_addr(SocketAddr::new(addr, prefix as u16));
    let code = if add {
        abi::net::ADDR_ADD
    } else {
        abi::net::ADDR_DEL
    };
    control(code, 0, 0).map(drop)
}

/// `ip route add|del`: `dest/prefix` (prefix 0: the default route) through `via`.
pub(crate) fn route(add: bool, dest: IpAddr, prefix: u8, via: IpAddr) -> Result<()> {
    put_addr(SocketAddr::new(dest, prefix as u16));
    let raw = to_raw(SocketAddr::new(via, 0));
    let size = core::mem::size_of::<SockAddr>();
    // SAFETY: SockAddr is plain repr(C) data; two fit in the region.
    unsafe {
        shm()
            .as_mut_ptr()
            .add(size)
            .cast::<SockAddr>()
            .write_unaligned(raw)
    };
    let code = if add {
        abi::net::ROUTE_ADD
    } else {
        abi::net::ROUTE_DEL
    };
    control(code, 0, 0).map(drop)
}

pub(crate) fn hostname() -> Result<alloc::string::String> {
    let n = control(abi::net::HOSTNAME, 0, 0)? as usize;
    Ok(alloc::string::String::from_utf8_lossy(&shm()[..n.min(abi::SHM_NET_SIZE)]).into_owned())
}

pub(crate) fn set_hostname(name: &str) -> Result<()> {
    if name.len() > 63 {
        return Err(Error::TooLarge);
    }
    shm()[..name.len()].copy_from_slice(name.as_bytes());
    control(abi::net::SET_HOSTNAME, 0, name.len() as u64).map(drop)
}

/// The resolver's DNS servers (`dig`'s default).
pub fn dns_servers() -> Result<alloc::vec::Vec<SocketAddr>> {
    let n = control(abi::net::DNS_SERVERS, 0, 0)? as usize;
    let size = core::mem::size_of::<SockAddr>();
    Ok((0..n).map(|i| get_addr(i * size)).collect())
}

/// What answered a `traceroute` probe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hop {
    /// A router on the way.
    Router(IpAddr),
    /// The destination itself.
    Reached(IpAddr),
    /// Someone said the destination cannot be reached.
    Unreachable(IpAddr),
}

/// One `traceroute` probe to `dst` (port 0: an ICMP echo, else UDP to that port) with hop
/// limit `ttl`: who answered and the round trip; `TimedOut` after 3 s.
pub fn trace(dst: SocketAddr, ttl: u8) -> Result<(Hop, Duration)> {
    put_addr(dst);
    let v = control(abi::net::TRACE, 0, ttl as u64)?;
    let from = get_addr(0).ip();
    let hop = match v >> 48 {
        abi::net::trace::HOP => Hop::Router(from),
        abi::net::trace::REACHED => Hop::Reached(from),
        _ => Hop::Unreachable(from),
    };
    Ok((hop, Duration::from_micros(v & 0xffff_ffff_ffff)))
}

/// Root (`capture`): starts capturing frames that match `filter`; `None` stops.
pub fn capture(filter: Option<abi::CaptureFilter>) -> Result<()> {
    match filter {
        Some(f) => {
            // SAFETY: CaptureFilter is plain repr(C) data; the region is larger.
            unsafe {
                shm()
                    .as_mut_ptr()
                    .cast::<abi::CaptureFilter>()
                    .write_unaligned(f)
            };
            control(abi::net::CAPTURE, 0, 1).map(drop)
        }
        None => control(abi::net::CAPTURE, 0, 0).map(drop),
    }
}

/// Root: captured frames as pcap records (header and frame each) into `out`, waiting at most
/// `wait`; how many bytes (0: none came).
pub fn capture_read(out: &mut [u8], wait: Duration) -> Result<usize> {
    let n = control(abi::net::CAPTURE_READ, wait.as_millis().max(1) as u64, 0)? as usize;
    let n = n.min(out.len());
    out[..n].copy_from_slice(&shm()[..n]);
    Ok(n)
}

/// `poll::ARM` on socket `h`.
pub(crate) fn arm(h: u64, events: u64) -> Result<u64> {
    control(abi::poll::ARM, events, h)
}

/// Root (`fw reload`): the text of `/etc/firewall` becomes `net`'s rules; how many.
/// `BadRequest` if it does not parse (`net` logs why).
pub fn fw_load(text: &str) -> Result<usize> {
    let shm = shm();
    if text.len() > shm.len() {
        return Err(Error::TooLarge);
    }
    shm[..text.len()].copy_from_slice(text.as_bytes());
    control(abi::net::FW_LOAD, 0, text.len() as u64).map(|n| n as usize)
}

/// Root (`fw list`): the rules in force, with their hits, as text.
pub fn fw_list() -> Result<alloc::string::String> {
    let n = control(abi::net::FW_LIST, 0, 0)? as usize;
    Ok(alloc::string::String::from_utf8_lossy(&shm()[..n.min(shm().len())]).into_owned())
}

/// ADR-44, root: a packet-filter plugin's host. Hands back the verdicts written in
/// `filter_page()` for batch `seq` (`judged` records; the first call: none) and waits for the
/// next batch; the number of its records. `fail_closed` and `pid` are taken at the first call.
/// `Closed`: the plugin was detached (`fw plugin unload`).
pub fn filter_wait(seq: u32, judged: usize, fail_closed: bool, pid: u64) -> Result<usize> {
    let offset = (seq as u64) << 32 | judged as u64;
    control(
        abi::net::FILTER_WAIT,
        offset,
        pid << 32 | fail_closed as u64,
    )
    .map(|n| n as usize)
}

/// The page `filter_wait`'s batches are in (`abi::net::filter`), and the verdicts go back in.
pub fn filter_page() -> &'static mut [u8] {
    shm()
}

/// Root (`fw plugin unload`): the plugin attached goes.
pub fn filter_detach() -> Result<()> {
    control(abi::net::FILTER_DETACH, 0, 0).map(drop)
}

/// Root (`fw plugin list`): the attached plugin's state, as text.
pub fn filter_status() -> Result<alloc::string::String> {
    let n = control(abi::net::FILTER_STATUS, 0, 0)? as usize;
    Ok(alloc::string::String::from_utf8_lossy(&shm()[..n.min(shm().len())]).into_owned())
}
