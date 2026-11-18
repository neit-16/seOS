//! `net` (ADR-24): the virtio-net card's driver and the TCP/IP stack (smoltcp) in
//! one process (ADR-3). Sockets are handles (ADR-9): `read`, `write` and `close` as for files,
//! the rest are `control` codes (`abi::net`, `docs/ipc/net.md`). Calls that must wait
//! (connect, accept, a read with no data, DNS, ping) get deferred replies. The stack's timers
//! are one `devices::ALARM` at its next deadline: nothing runs while the network is idle.
#![no_std]
#![no_main]

extern crate alloc;

mod nic;
mod ntp;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::Cell;
use core::net::Ipv4Addr;
use core::sync::atomic::Ordering;

use libos::sel4::{seL4_IPCBuffer, seL4_Word};
use libos::{eprintln, println};
use server::{Ctx, Handler, Op, Reply, Request, Response, Status, Token};
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::ChecksumCapabilities;
use smoltcp::socket::{dhcpv4, dns, icmp, tcp, udp};
use smoltcp::time::Instant;
use smoltcp::wire::{
    DnsQueryType, EthernetAddress, HardwareAddress, Icmpv4Packet, Icmpv4Repr, IpAddress, IpCidr,
    IpEndpoint, Ipv4Cidr,
};
use virtio_net::virtio_drivers::transport::Transport as _;
use virtio_net::virtio_drivers::transport::pci::PciTransport;
use virtio_net::virtio_drivers::transport::pci::bus::{DeviceFunction, PciRoot};

use nic::Nic;

libos::entry!(main);

/// Each TCP socket's buffers: 16 KiB each way (the plan's budget).
const TCP_BUF: usize = 16 << 10;
/// Sockets of all kinds, all clients together.
const MAX_SOCKETS: usize = 64;
/// Listening sockets kept ready per listener (connections arriving together).
const BACKLOG: usize = 2;
const CONNECT_MS: u64 = 10_000;
const PING_MS: u64 = 2_000;
/// A closed TCP socket keeps its buffers this long to send what is left and its FIN.
const LINGER_MS: u64 = 10_000;
/// First local port for outgoing connections and `UDP_BIND` of port 0.
const EPHEMERAL: u16 = 49152;

fn now_us() -> u64 {
    libos::now().as_micros() as u64
}

fn instant() -> Instant {
    Instant::from_micros(now_us() as i64)
}

fn ip(v: u32) -> IpAddress {
    IpAddress::Ipv4(Ipv4Addr::from_bits(v))
}

/// The address `net` keeps for its loopback interface.
const LOOPBACK: Ipv4Cidr = Ipv4Cidr::new(Ipv4Addr::LOCALHOST, 8);

fn sock_addr(e: IpEndpoint) -> abi::SockAddr {
    let IpAddress::Ipv4(a) = e.addr;
    let mut raw = abi::SockAddr {
        family: 4,
        port: e.port,
        ..abi::SockAddr::default()
    };
    raw.addr[..4].copy_from_slice(&a.octets());
    raw
}

/// The `SockAddr` at session offset 0 (IPv4 only).
fn read_addr(shm: &[u8]) -> Result<(u32, u16), Status> {
    // SAFETY: SockAddr is plain repr(C) data; the session region is larger.
    let raw = unsafe { shm.as_ptr().cast::<abi::SockAddr>().read_unaligned() };
    match raw.family {
        4 => Ok((
            u32::from_be_bytes(raw.addr[..4].try_into().unwrap()),
            raw.port,
        )),
        6 => Err(Status::NotFound),
        _ => Err(Status::BadRequest),
    }
}

fn write_addr(shm: &mut [u8], at: usize, e: IpEndpoint) {
    // SAFETY: as above; callers leave room for one.
    unsafe {
        shm.as_mut_ptr()
            .add(at)
            .cast::<abi::SockAddr>()
            .write_unaligned(sock_addr(e))
    }
}

fn tcp_state(s: tcp::State) -> u8 {
    use tcp::State::*;
    match s {
        Closed => 0,
        Listen => 1,
        SynSent => 2,
        SynReceived => 3,
        Established => 4,
        FinWait1 => 5,
        FinWait2 => 6,
        CloseWait => 7,
        Closing => 8,
        LastAck => 9,
        TimeWait => 10,
    }
}

fn ipc_buffer() -> &'static mut seL4_IPCBuffer {
    // SAFETY: init maps the IPC buffer there; net is single-threaded.
    unsafe { &mut *(abi::IPC_BUFFER as *mut seL4_IPCBuffer) }
}

fn net_page() -> &'static abi::NetPage {
    // SAFETY: init maps the NetPage at NET_PAGE before starting net; its fields are atomics.
    unsafe { &*(abi::NET_PAGE as *const abi::NetPage) }
}

/// TCP buffers live in the DMA region after the driver's part: a fixed number of chunks, so
/// `net`'s memory is fixed too (at most 4 MB in all).
struct Chunks {
    base: usize,
    used: Vec<bool>,
}

impl Chunks {
    fn take(&mut self) -> Option<usize> {
        let i = self.used.iter().position(|u| !u)?;
        self.used[i] = true;
        Some(i)
    }

    /// The two buffers of chunk `i`.
    fn buffers(&self, i: usize) -> (&'static mut [u8], &'static mut [u8]) {
        let at = self.base + i * 2 * TCP_BUF;
        // SAFETY: chunk `i` is inside the mapped DMA region and handed to one socket at a time;
        // it is given back only after that socket was removed from the set.
        unsafe {
            (
                core::slice::from_raw_parts_mut(at as *mut u8, TCP_BUF),
                core::slice::from_raw_parts_mut((at + TCP_BUF) as *mut u8, TCP_BUF),
            )
        }
    }
}

enum Kind {
    Tcp(SocketHandle, usize),
    /// Listening sockets for `port`, each with its chunk.
    Listen(u16, Vec<(SocketHandle, usize)>),
    Udp(SocketHandle),
}

struct Sock {
    client: u64,
    kind: Kind,
    /// `SET_TIMEOUT`, in µs.
    timeout: Option<u64>,
    /// `opt::NONBLOCK`: calls that would wait answer `WouldBlock`.
    nonblocking: bool,
    /// `shutdown(Read)`: reads return 0.
    read_shut: bool,
}

impl Sock {
    fn new(client: u64, kind: Kind) -> Sock {
        Sock {
            client,
            kind,
            timeout: None,
            nonblocking: false,
            read_shut: false,
        }
    }
}

enum Wait {
    Connect {
        h: usize,
        remote: (u32, u16),
        started: bool,
    },
    Read {
        h: usize,
        off: usize,
        len: usize,
    },
    Write {
        h: usize,
        off: usize,
        len: usize,
    },
    Accept {
        h: usize,
    },
    Recv {
        h: usize,
        room: usize,
    },
    Resolve {
        name: String,
        query: Option<dns::QueryHandle>,
        tries: u8,
    },
    Ping {
        addr: u32,
        seq: u16,
        sent: Option<u64>,
    },
}

struct Pending {
    token: Token,
    badge: u64,
    wait: Wait,
    /// When it fails with `TimedOut` (µs).
    deadline: Option<u64>,
}

struct Net {
    nic: Option<Nic>,
    iface: Option<Interface>,
    sockets: SocketSet<'static>,
    socks: Vec<Option<Sock>>,
    chunks: Chunks,
    /// Closed TCP sockets sending their last data: socket, chunk, when to drop them anyway.
    closing: Vec<(SocketHandle, usize, u64)>,
    pending: Vec<Pending>,
    dhcp: Option<SocketHandle>,
    dns: SocketHandle,
    icmp: SocketHandle,
    ident: u16,
    info: abi::NetInfo,
    /// When the alarm asked from `devices` fires (µs).
    alarm: Option<u64>,
    next_port: Cell<u16>,
    /// The clock's SNTP query, until it is answered or given up.
    ntp: Option<ntp::Ntp>,
    /// `poll::ARM`s not ready yet: client, socket index, events (ADR-30).
    armed: Vec<(u64, usize, u64)>,
}

/// The caller's session with `net`: only `SHM_NET_SIZE` bytes of its region are mapped.
fn session(badge: u64) -> &'static mut [u8] {
    &mut server::shm(badge)[..abi::SHM_NET_SIZE]
}

fn client_of(badge: u64) -> u64 {
    ipc::badge_client(badge)
}

impl Net {
    fn configured(&self) -> bool {
        self.info.ip != 0
    }

    fn sock(&mut self, badge: u64, h: u64) -> Result<&mut Sock, Status> {
        let client = client_of(badge);
        self.socks
            .get_mut((h as usize).wrapping_sub(1))
            .and_then(Option::as_mut)
            .filter(|s| s.client == client)
            .ok_or(Status::BadHandle)
    }

    fn add_sock(&mut self, sock: Sock) -> Result<u64, Status> {
        let i = self
            .socks
            .iter()
            .position(Option::is_none)
            .ok_or(Status::NoMemory)?;
        self.socks[i] = Some(sock);
        Ok(i as u64 + 1)
    }

    fn port(&self) -> u16 {
        let p = self.next_port.get();
        self.next_port
            .set(if p == u16::MAX { EPHEMERAL } else { p + 1 });
        p
    }

    fn port_in_use(&self, port: u16) -> bool {
        self.socks.iter().flatten().any(|s| match &s.kind {
            Kind::Listen(p, _) => *p == port,
            Kind::Udp(h) => self.sockets.get::<udp::Socket>(*h).endpoint().port == port,
            Kind::Tcp(..) => false,
        })
    }

    fn new_tcp(&mut self) -> Result<(SocketHandle, usize), Status> {
        let chunk = self.chunks.take().ok_or(Status::NoMemory)?;
        let (rx, tx) = self.chunks.buffers(chunk);
        let socket = tcp::Socket::new(tcp::SocketBuffer::new(rx), tcp::SocketBuffer::new(tx));
        Ok((self.sockets.add(socket), chunk))
    }

    fn drop_tcp(&mut self, handle: SocketHandle, chunk: usize) {
        drop(self.sockets.remove(handle));
        self.chunks.used[chunk] = false;
    }

    /// Ends socket `h`: TCP connections close gracefully in the background.
    fn close(&mut self, h: usize) {
        let Some(sock) = self.socks.get_mut(h).and_then(Option::take) else {
            return;
        };
        self.armed.retain(|&(_, j, _)| j != h);
        match sock.kind {
            Kind::Tcp(handle, chunk) => {
                self.sockets.get_mut::<tcp::Socket>(handle).close();
                self.closing
                    .push((handle, chunk, now_us() + LINGER_MS * 1000));
            }
            Kind::Listen(_, ready) => {
                for (handle, chunk) in ready {
                    self.drop_tcp(handle, chunk);
                }
            }
            Kind::Udp(handle) => drop(self.sockets.remove(handle)),
        }
    }

    fn defer(&mut self, ctx: &mut Ctx, badge: u64, wait: Wait, timeout_us: Option<u64>) -> Reply {
        let h = match &wait {
            Wait::Read { h, .. }
            | Wait::Write { h, .. }
            | Wait::Accept { h }
            | Wait::Recv { h, .. } => Some(*h),
            _ => None,
        };
        if let Some(h) = h
            && self.socks[h].as_ref().is_some_and(|s| s.nonblocking)
        {
            let mut wait = wait;
            return Reply::Now(
                self.progress(badge, &mut wait)
                    .unwrap_or(Response::err(Status::WouldBlock)),
            );
        }
        match ctx.defer() {
            Some(token) => {
                self.pending.push(Pending {
                    token,
                    badge,
                    wait,
                    deadline: timeout_us.map(|t| now_us() + t),
                });
                Reply::Later
            }
            None => Reply::Now(Response::err(Status::WouldBlock)),
        }
    }

    /// What socket `h` is ready for now (`poll::*`).
    fn ready(&self, h: usize) -> u64 {
        use abi::poll::{HUP, READ, WRITE};
        let Some(sock) = self.socks.get(h).and_then(Option::as_ref) else {
            return HUP;
        };
        match &sock.kind {
            &Kind::Tcp(handle, _) => {
                let s = self.sockets.get::<tcp::Socket>(handle);
                let mut r = 0;
                // The end of data is readable too: the read returns 0.
                if s.can_recv() || !s.may_recv() || sock.read_shut {
                    r |= READ;
                }
                if s.can_send() {
                    r |= WRITE;
                }
                if s.state() == tcp::State::Closed {
                    r |= HUP;
                }
                r
            }
            Kind::Listen(_, ready) => {
                let any = ready.iter().any(|&(s, _)| {
                    let st = self.sockets.get::<tcp::Socket>(s).state();
                    matches!(st, tcp::State::Established | tcp::State::CloseWait)
                });
                if any { READ } else { 0 }
            }
            &Kind::Udp(handle) => {
                let s = self.sockets.get::<udp::Socket>(handle);
                (if s.can_recv() { READ } else { 0 }) | (if s.can_send() { WRITE } else { 0 })
            }
        }
    }

    /// Wakes the clients whose armed sockets became ready (ADR-30).
    fn wake_armed(&mut self) {
        let mut armed = core::mem::take(&mut self.armed);
        armed.retain(|&(client, h, events)| {
            let ready = self.ready(h) & (events | abi::poll::HUP) != 0;
            if ready {
                server::ready(client);
            }
            !ready
        });
        self.armed = armed;
    }

    fn control(&mut self, ctx: &mut Ctx, badge: u64, req: Request) -> Result<Reply, Status> {
        let shm = session(badge);
        let root = ipc::badge_uid(badge) == 0;
        let now = Ok::<Reply, Status>;
        match req.handle {
            abi::net::TCP_CONNECT => {
                let (addr, port) = read_addr(shm)?;
                let (handle, chunk) = self.new_tcp()?;
                let h = match self.add_sock(Sock::new(client_of(badge), Kind::Tcp(handle, chunk))) {
                    Ok(h) => h,
                    Err(e) => {
                        self.drop_tcp(handle, chunk);
                        return Err(e);
                    }
                };
                let ms = if req.len == 0 { CONNECT_MS } else { req.len };
                let wait = Wait::Connect {
                    h: h as usize - 1,
                    remote: (addr, port),
                    started: false,
                };
                Ok(self.defer(ctx, badge, wait, Some(ms * 1000)))
            }
            abi::net::TCP_LISTEN => {
                let port = req.offset as u16;
                if port == 0 || req.offset > u16::MAX as u64 {
                    return Err(Status::BadRequest);
                }
                if port < 1024 && !root {
                    return Err(Status::NotPermitted);
                }
                if self.port_in_use(port) {
                    return Err(Status::Exists);
                }
                let mut ready = Vec::new();
                for _ in 0..BACKLOG {
                    let Ok((handle, chunk)) = self.new_tcp() else {
                        break;
                    };
                    let _ = self.sockets.get_mut::<tcp::Socket>(handle).listen(port);
                    ready.push((handle, chunk));
                }
                if ready.is_empty() {
                    return Err(Status::NoMemory);
                }
                let h = self.add_sock(Sock::new(client_of(badge), Kind::Listen(port, ready)))?;
                now(Reply::Now(Response::ok(h)))
            }
            abi::net::ACCEPT => {
                let sock = self.sock(badge, req.len)?;
                if !matches!(sock.kind, Kind::Listen(..)) {
                    return Err(Status::BadHandle);
                }
                let timeout = sock.timeout;
                let h = req.len as usize - 1;
                Ok(self.defer(ctx, badge, Wait::Accept { h }, timeout))
            }
            abi::net::UDP_BIND => {
                let mut port = req.offset as u16;
                if req.offset > u16::MAX as u64 {
                    return Err(Status::BadRequest);
                }
                if port != 0 && port < 1024 && !root {
                    return Err(Status::NotPermitted);
                }
                if port == 0 {
                    port = self.port();
                }
                if self.port_in_use(port) {
                    return Err(Status::Exists);
                }
                let buffer =
                    || udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 8], vec![0; 8192]);
                let mut socket = udp::Socket::new(buffer(), buffer());
                socket.bind(port).map_err(|_| Status::BadRequest)?;
                let handle = self.sockets.add(socket);
                let h = self.add_sock(Sock::new(client_of(badge), Kind::Udp(handle)));
                if h.is_err() {
                    drop(self.sockets.remove(handle));
                }
                now(Reply::Now(Response::ok(h?)))
            }
            abi::net::SEND_TO => {
                let (h, n) = (req.len >> 32, (req.len & 0xffff_ffff) as usize);
                if n > shm.len() - abi::net::DATA {
                    return Err(Status::TooLarge);
                }
                let Kind::Udp(handle) = self.sock(badge, h)?.kind else {
                    return Err(Status::BadHandle);
                };
                let (addr, port) = read_addr(shm)?;
                let to = IpEndpoint::new(ip(addr), port);
                self.sockets
                    .get_mut::<udp::Socket>(handle)
                    .send_slice(&shm[abi::net::DATA..abi::net::DATA + n], to)
                    .map_err(|_| Status::WouldBlock)?;
                now(Reply::Now(Response::ok(n as u64)))
            }
            abi::net::RECV_FROM => {
                let (h, room) = (req.len >> 32, (req.len & 0xffff_ffff) as usize);
                if room + abi::net::DATA > shm.len() {
                    return Err(Status::TooLarge);
                }
                let sock = self.sock(badge, h)?;
                if !matches!(sock.kind, Kind::Udp(_)) {
                    return Err(Status::BadHandle);
                }
                let timeout = sock.timeout;
                let wait = Wait::Recv {
                    h: h as usize - 1,
                    room,
                };
                Ok(self.defer(ctx, badge, wait, timeout))
            }
            abi::net::RESOLVE => {
                let len = req.len as usize;
                let name = core::str::from_utf8(shm.get(..len).ok_or(Status::TooLarge)?)
                    .map_err(|_| Status::BadRequest)?;
                if let Ok(a) = name.parse::<Ipv4Addr>() {
                    write_addr(shm, 0, IpEndpoint::new(IpAddress::Ipv4(a), 0));
                    return now(Reply::Now(Response::ok(1)));
                }
                let wait = Wait::Resolve {
                    name: name.into(),
                    query: None,
                    tries: 0,
                };
                Ok(self.defer(ctx, badge, wait, Some(CONNECT_MS * 1000)))
            }
            abi::net::PING => {
                let wait = Wait::Ping {
                    addr: req.offset as u32,
                    seq: req.len as u16,
                    sent: None,
                };
                Ok(self.defer(ctx, badge, wait, Some(PING_MS * 1000)))
            }
            abi::net::INFO => {
                let mut info = self.info;
                if let Some(nic) = &self.nic {
                    (info.rx_packets, info.tx_packets) = (nic.rx.get(), nic.tx.get());
                }
                let n = core::mem::size_of::<abi::NetInfo>();
                // SAFETY: NetInfo is plain repr(C) data; the session region is larger.
                let bytes = unsafe {
                    core::slice::from_raw_parts(&info as *const abi::NetInfo as *const u8, n)
                };
                shm[..n].copy_from_slice(bytes);
                now(Reply::Now(Response::ok(0)))
            }
            abi::net::SET_OPTION => {
                let (option, h) = (req.len >> 32, req.len & 0xffff_ffff);
                let sock = self.sock(badge, h)?;
                match (option, &sock.kind) {
                    (abi::net::opt::NONBLOCK, _) => sock.nonblocking = req.offset != 0,
                    (abi::net::opt::NODELAY, &Kind::Tcp(handle, _)) => self
                        .sockets
                        .get_mut::<tcp::Socket>(handle)
                        .set_nagle_enabled(req.offset == 0),
                    (abi::net::opt::KEEPALIVE, &Kind::Tcp(handle, _)) => {
                        self.sockets.get_mut::<tcp::Socket>(handle).set_keep_alive(
                            (req.offset != 0)
                                .then(|| smoltcp::time::Duration::from_millis(req.offset)),
                        )
                    }
                    _ => return Err(Status::BadRequest),
                }
                now(Reply::Now(Response::ok(0)))
            }
            abi::net::SHUTDOWN => {
                let sock = self.sock(badge, req.len)?;
                let &Kind::Tcp(handle, _) = &sock.kind else {
                    return Err(Status::BadHandle);
                };
                if req.offset & !abi::net::shut::BOTH != 0 || req.offset == 0 {
                    return Err(Status::BadRequest);
                }
                if req.offset & abi::net::shut::READ != 0 {
                    sock.read_shut = true;
                }
                if req.offset & abi::net::shut::WRITE != 0 {
                    self.sockets.get_mut::<tcp::Socket>(handle).close();
                }
                now(Reply::Now(Response::ok(0)))
            }
            abi::net::LOCAL_ADDR | abi::net::PEER_ADDR => {
                let local = req.handle == abi::net::LOCAL_ADDR;
                let sock = self.sock(badge, req.len)?;
                let e = match &sock.kind {
                    &Kind::Tcp(handle, _) => {
                        let s = self.sockets.get::<tcp::Socket>(handle);
                        if local {
                            s.local_endpoint()
                        } else {
                            s.remote_endpoint()
                        }
                    }
                    Kind::Listen(port, _) if local => Some(IpEndpoint::new(ip(0), *port)),
                    &Kind::Udp(handle) if local => {
                        let l = self.sockets.get::<udp::Socket>(handle).endpoint();
                        Some(IpEndpoint::new(l.addr.unwrap_or(ip(0)), l.port))
                    }
                    _ => None,
                };
                let e = e.ok_or(Status::NotFound)?;
                write_addr(shm, 0, e);
                now(Reply::Now(Response::ok(0)))
            }
            abi::net::SOCKETS => {
                let size = core::mem::size_of::<abi::SockInfo>();
                let mut n = 0;
                for sock in self.socks.iter().flatten() {
                    if (n + 1) * size > shm.len() {
                        break;
                    }
                    let mut info = abi::SockInfo {
                        client: sock.client as u16,
                        ..abi::SockInfo::default()
                    };
                    let (local, remote) = match &sock.kind {
                        &Kind::Tcp(handle, _) => {
                            let s = self.sockets.get::<tcp::Socket>(handle);
                            info.kind = abi::sock::TCP;
                            info.state = tcp_state(s.state());
                            (s.local_endpoint(), s.remote_endpoint())
                        }
                        Kind::Listen(port, _) => {
                            info.kind = abi::sock::LISTEN;
                            info.state = tcp_state(tcp::State::Listen);
                            (Some(IpEndpoint::new(ip(0), *port)), None)
                        }
                        &Kind::Udp(handle) => {
                            let l = self.sockets.get::<udp::Socket>(handle).endpoint();
                            info.kind = abi::sock::UDP;
                            (Some(IpEndpoint::new(l.addr.unwrap_or(ip(0)), l.port)), None)
                        }
                    };
                    info.local = local.map(sock_addr).unwrap_or_default();
                    info.remote = remote.map(sock_addr).unwrap_or_default();
                    // SAFETY: SockInfo is plain repr(C) data; `n` records fit (checked above).
                    unsafe {
                        shm.as_mut_ptr()
                            .cast::<abi::SockInfo>()
                            .add(n)
                            .write_unaligned(info)
                    };
                    n += 1;
                }
                now(Reply::Now(Response::ok(n as u64)))
            }
            abi::poll::ARM => {
                let h = req.len;
                self.sock(badge, h)?;
                let i = h as usize - 1;
                let ready = self.ready(i) & (req.offset | abi::poll::HUP);
                let client = client_of(badge);
                self.armed.retain(|&(c, j, _)| !(c == client && j == i));
                if ready == 0 {
                    self.armed.push((client, i, req.offset));
                }
                now(Reply::Now(Response::ok(ready)))
            }
            abi::net::SET_TIMEOUT => {
                let sock = self.sock(badge, req.len)?;
                sock.timeout = (req.offset != 0).then_some(req.offset * 1000);
                now(Reply::Now(Response::ok(0)))
            }
            _ => Err(Status::BadRequest),
        }
    }

    fn handle_request(&mut self, ctx: &mut Ctx, badge: u64, req: Request) -> Result<Reply, Status> {
        if self.iface.is_none() {
            return Err(Status::NotFound); // no network card
        }
        let check = |off: u64, len: u64| {
            off.checked_add(len)
                .is_some_and(|end| end <= abi::SHM_NET_SIZE as u64)
        };
        match req.op {
            Op::Control => self.control(ctx, badge, req),
            Op::Read | Op::Write if !check(req.offset, req.len) => Err(Status::TooLarge),
            Op::Read | Op::Write => {
                let sock = self.sock(badge, req.handle)?;
                if !matches!(sock.kind, Kind::Tcp(..)) {
                    return Err(Status::BadHandle);
                }
                if req.op == Op::Read && sock.read_shut {
                    return Ok(Reply::Now(Response::ok(0)));
                }
                let timeout = if req.op == Op::Read {
                    sock.timeout
                } else {
                    None
                };
                let (h, off, len) = (
                    req.handle as usize - 1,
                    req.offset as usize,
                    req.len as usize,
                );
                let wait = if req.op == Op::Read {
                    Wait::Read { h, off, len }
                } else {
                    Wait::Write { h, off, len }
                };
                Ok(self.defer(ctx, badge, wait, timeout))
            }
            Op::Close => {
                self.sock(badge, req.handle)?;
                self.close(req.handle as usize - 1);
                Ok(Reply::Now(Response::ok(0)))
            }
            _ => Err(Status::BadRequest),
        }
    }

    /// Moves a waiting call forward. `Some(response)`: it is done.
    fn progress(&mut self, badge: u64, wait: &mut Wait) -> Option<Response> {
        let shm = session(badge);
        let configured = self.configured();
        let iface = self.iface.as_mut().unwrap();
        match wait {
            Wait::Connect { h, remote, started } => {
                let Some(Sock {
                    kind: Kind::Tcp(handle, _),
                    ..
                }) = self.socks[*h]
                else {
                    return Some(Response::err(Status::Closed));
                };
                let socket = self.sockets.get_mut::<tcp::Socket>(handle);
                if !*started {
                    if !configured && !LOOPBACK.contains_addr(&Ipv4Addr::from_bits(remote.0)) {
                        return None;
                    }
                    let port = {
                        let p = self.next_port.get();
                        self.next_port
                            .set(if p == u16::MAX { EPHEMERAL } else { p + 1 });
                        p
                    };
                    if socket
                        .connect(iface.context(), (ip(remote.0), remote.1), port)
                        .is_err()
                    {
                        return Some(Response::err(Status::BadRequest));
                    }
                    *started = true;
                }
                match socket.state() {
                    tcp::State::Established => Some(Response::ok(*h as u64 + 1)),
                    tcp::State::Closed => Some(Response::err(Status::Refused)),
                    _ => None,
                }
            }
            Wait::Read { h, off, len } => {
                let Some(Sock {
                    kind: Kind::Tcp(handle, _),
                    ..
                }) = self.socks[*h]
                else {
                    return Some(Response::err(Status::Closed));
                };
                let socket = self.sockets.get_mut::<tcp::Socket>(handle);
                if socket.can_recv() {
                    let n = socket.recv_slice(&mut shm[*off..*off + *len]).unwrap_or(0);
                    return Some(Response::ok(n as u64));
                }
                // The peer closed its side (end of data) or the connection is gone.
                (!socket.may_recv()).then_some(Response::ok(0))
            }
            Wait::Write { h, off, len } => {
                let Some(Sock {
                    kind: Kind::Tcp(handle, _),
                    ..
                }) = self.socks[*h]
                else {
                    return Some(Response::err(Status::Closed));
                };
                let socket = self.sockets.get_mut::<tcp::Socket>(handle);
                if !socket.may_send() {
                    return Some(Response::err(Status::Closed));
                }
                if *len == 0 {
                    return Some(Response::ok(0));
                }
                match socket.send_slice(&shm[*off..*off + *len]) {
                    Ok(0) => None,
                    Ok(n) => Some(Response::ok(n as u64)),
                    Err(_) => Some(Response::err(Status::Closed)),
                }
            }
            Wait::Accept { h } => {
                let client = client_of(badge);
                let Some(Sock {
                    kind: Kind::Listen(port, ready),
                    ..
                }) = self.socks[*h].as_mut()
                else {
                    return Some(Response::err(Status::Closed));
                };
                let port = *port;
                let i = ready.iter().position(|&(s, _)| {
                    let st = self.sockets.get::<tcp::Socket>(s).state();
                    matches!(st, tcp::State::Established | tcp::State::CloseWait)
                })?;
                let (handle, chunk) = ready.remove(i);
                let peer = self.sockets.get::<tcp::Socket>(handle).remote_endpoint();
                // A fresh listening socket takes its place, when memory allows.
                if let Ok((s, c)) = self.new_tcp() {
                    let _ = self.sockets.get_mut::<tcp::Socket>(s).listen(port);
                    if let Some(Sock {
                        kind: Kind::Listen(_, ready),
                        ..
                    }) = self.socks[*h].as_mut()
                    {
                        ready.push((s, c));
                    }
                }
                match self.add_sock(Sock::new(client, Kind::Tcp(handle, chunk))) {
                    Ok(new) => {
                        if let Some(peer) = peer {
                            write_addr(shm, 0, peer);
                        }
                        Some(Response::ok(new))
                    }
                    Err(e) => {
                        self.drop_tcp(handle, chunk);
                        Some(Response::err(e))
                    }
                }
            }
            Wait::Recv { h, room } => {
                let Some(Sock {
                    kind: Kind::Udp(handle),
                    ..
                }) = self.socks[*h]
                else {
                    return Some(Response::err(Status::Closed));
                };
                let socket = self.sockets.get_mut::<udp::Socket>(handle);
                let d = abi::net::DATA;
                let (n, meta) = socket.recv_slice(&mut shm[d..d + *room]).ok()?;
                write_addr(shm, 0, meta.endpoint);
                Some(Response::ok(n as u64))
            }
            Wait::Resolve { name, query, tries } => {
                if self.info.dns == 0 {
                    return None;
                }
                let socket = self.sockets.get_mut::<dns::Socket>(self.dns);
                let q = match *query {
                    Some(q) => q,
                    None => {
                        match socket.start_query(iface.context(), name.as_str(), DnsQueryType::A) {
                            Ok(q) => {
                                *query = Some(q);
                                q
                            }
                            Err(_) => return Some(Response::err(Status::BadRequest)),
                        }
                    }
                };
                match socket.get_query_result(q) {
                    Ok(addrs) if addrs.is_empty() => Some(Response::err(Status::NotFound)),
                    Ok(addrs) => {
                        let size = core::mem::size_of::<abi::SockAddr>();
                        let n = addrs.len().min(shm.len() / size);
                        for (i, a) in addrs.iter().take(n).enumerate() {
                            write_addr(shm, i * size, IpEndpoint::new(*a, 0));
                        }
                        Some(Response::ok(n as u64))
                    }
                    Err(dns::GetQueryResultError::Pending) => None,
                    Err(_) => {
                        // The slot is free again. The NAT's resolver fails now and then: ask
                        // again, three times in all.
                        *query = None;
                        *tries += 1;
                        (*tries >= 3).then_some(Response::err(Status::NotFound))
                    }
                }
            }
            Wait::Ping { addr, seq, sent } => {
                if sent.is_none() && configured {
                    let socket = self.sockets.get_mut::<icmp::Socket>(self.icmp);
                    let payload = [0x5au8; 32];
                    let repr = Icmpv4Repr::EchoRequest {
                        ident: self.ident,
                        seq_no: *seq,
                        data: &payload,
                    };
                    if let Ok(buf) = socket.send(repr.buffer_len(), ip(*addr)) {
                        repr.emit(
                            &mut Icmpv4Packet::new_unchecked(buf),
                            &ChecksumCapabilities::default(),
                        );
                        *sent = Some(now_us());
                    }
                }
                None // answered when the reply arrives (`echo_replies`)
            }
        }
    }

    /// Echo replies for pending `PING`s.
    fn echo_replies(&mut self, ctx: &mut Ctx) {
        loop {
            let socket = self.sockets.get_mut::<icmp::Socket>(self.icmp);
            let Ok((data, _from)) = socket.recv() else {
                return;
            };
            let at = now_us();
            let reply = Icmpv4Packet::new_checked(data)
                .ok()
                .and_then(|p| Icmpv4Repr::parse(&p, &ChecksumCapabilities::default()).ok());
            let Some(Icmpv4Repr::EchoReply { ident, seq_no, .. }) = reply else {
                continue;
            };
            if ident != self.ident {
                continue;
            }
            if let Some(i) = self.pending.iter().position(
                |p| matches!(p.wait, Wait::Ping { seq, sent: Some(_), .. } if seq == seq_no),
            ) {
                let p = self.pending.remove(i);
                let Wait::Ping { sent: Some(t), .. } = p.wait else {
                    unreachable!()
                };
                ctx.respond(p.token, Response::ok(at - t));
            }
        }
    }

    /// DHCP: the address, gateway and DNS server come and go.
    fn dhcp_events(&mut self) {
        let Some(handle) = self.dhcp else { return };
        let event = match self.sockets.get_mut::<dhcpv4::Socket>(handle).poll() {
            Some(dhcpv4::Event::Configured(c)) => {
                // VirtualBox's NAT turns a host's IPv6 resolver (fe80::1) into a bogus IPv4 one
                // (0.192.249.101) and lists it first: take the first usable server.
                let dns = c.dns_servers.iter().copied().find(|a| {
                    a.octets()[0] != 0 && !a.is_loopback() && !a.is_multicast() && !a.is_broadcast()
                });
                Some(Some((c.address, c.router, dns)))
            }
            Some(dhcpv4::Event::Deconfigured) => Some(None),
            None => None,
        };
        let iface = self.iface.as_mut().unwrap();
        match event {
            Some(Some((cidr, gw, dns))) => {
                apply(iface, cidr, gw);
                self.info.config = 1;
                self.set_addresses(cidr, gw, dns);
                println!(
                    "net: {cidr} via DHCP, gateway {}, DNS {}",
                    gw.unwrap_or(Ipv4Addr::UNSPECIFIED),
                    dns.unwrap_or(Ipv4Addr::UNSPECIFIED)
                );
            }
            Some(None) => {
                iface.update_ip_addrs(|a| {
                    a.clear();
                    let _ = a.push(IpCidr::Ipv4(LOOPBACK));
                });
                if let Some(nic) = &self.nic {
                    nic.ip.set(0);
                }
                iface.routes_mut().remove_default_ipv4_route();
                (self.info.ip, self.info.config) = (0, 0);
            }
            None => {}
        }
    }

    fn set_addresses(&mut self, cidr: Ipv4Cidr, gw: Option<Ipv4Addr>, dns: Option<Ipv4Addr>) {
        self.info.ip = cidr.address().to_bits();
        if let Some(nic) = &self.nic {
            nic.ip.set(self.info.ip);
        }
        self.info.prefix = cidr.prefix_len();
        self.info.gateway = gw.map_or(0, Ipv4Addr::to_bits);
        self.info.dns = dns.map_or(0, Ipv4Addr::to_bits);
        let servers: Vec<IpAddress> = dns.into_iter().map(IpAddress::Ipv4).collect();
        self.sockets
            .get_mut::<dns::Socket>(self.dns)
            .update_servers(&servers);
    }

    /// The clock's SNTP query: resolve the server, send, wait for the answer; each attempt ends
    /// at its deadline, then the next one waits twice as long.
    fn sntp(&mut self) {
        if !self.configured() {
            return;
        }
        let Some(mut n) = self.ntp.take() else { return };
        let at = now_us();
        if n.deadline == 0 {
            n.deadline = at + ntp::FIRST_WAIT_US;
        }
        if at >= n.deadline {
            if let Some(udp) = n.udp.take() {
                drop(self.sockets.remove(udp));
            }
            n.tries += 1;
            if n.tries >= ntp::TRIES {
                eprintln!(
                    "net: no answer from the time servers ({}); keeping the RTC's time",
                    n.servers.join(" ")
                );
                return;
            }
            n.server = n.servers[n.tries as usize % n.servers.len()].clone();
            (n.addr, n.query) = (n.server.parse().ok(), None);
            n.deadline = at + (ntp::FIRST_WAIT_US << n.tries);
        }
        if n.addr.is_none() {
            n.addr = n.server.parse().ok();
        }
        if n.addr.is_none() && self.info.dns != 0 {
            let iface = self.iface.as_mut().unwrap();
            let socket = self.sockets.get_mut::<dns::Socket>(self.dns);
            match n.query {
                None => {
                    n.query = socket
                        .start_query(iface.context(), &n.server, DnsQueryType::A)
                        .ok()
                }
                Some(q) => match socket.get_query_result(q) {
                    Ok(addrs) => n.addr = addrs.iter().map(|IpAddress::Ipv4(a)| *a).next(),
                    Err(dns::GetQueryResultError::Pending) => {}
                    Err(_) => n.query = None, // asked again at the next pump
                },
            }
        }
        let Some(addr) = n.addr else {
            self.ntp = Some(n);
            return;
        };
        let server = IpEndpoint::new(IpAddress::Ipv4(addr), ntp::PORT);
        let udp = match n.udp {
            Some(udp) => udp,
            None => {
                let buffer =
                    || udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 2], vec![0; 128]);
                let mut socket = udp::Socket::new(buffer(), buffer());
                let _ = libos::random(&mut n.nonce);
                if socket.bind(self.port()).is_err()
                    || socket.send_slice(&ntp::request(n.nonce), server).is_err()
                {
                    self.ntp = Some(n);
                    return;
                }
                n.sent = at;
                let udp = self.sockets.add(socket);
                n.udp = Some(udp);
                udp
            }
        };
        let mut answer = [0u8; 128];
        while let Ok((len, meta)) = self
            .sockets
            .get_mut::<udp::Socket>(udp)
            .recv_slice(&mut answer)
        {
            let Some(times) = (meta.endpoint == server)
                .then(|| ntp::parse(&answer[..len], n.nonce))
                .flatten()
            else {
                continue;
            };
            let wall = ntp::now(times, n.sent, now_us());
            let before = libos::wall_clock().unwrap_or(0) as i64;
            let devices = libos::Handle::from_slot(abi::CAP_DEVICES);
            match devices.call(
                Op::Control,
                abi::devices::SET_WALL_CLOCK,
                wall,
                abi::devices::clock::NTP,
            ) {
                Ok(_) => println!(
                    "net: time from {} ({addr}); the RTC was {} s off",
                    n.server,
                    (wall / 1_000_000) as i64 - before
                ),
                Err(e) => eprintln!("net: cannot set the clock: {e:?}"),
            }
            drop(self.sockets.remove(udp));
            return;
        }
        self.ntp = Some(n);
    }

    /// Clients that ended: their sockets close and their waiting calls are forgotten.
    fn forget_ended(&mut self, ctx: &mut Ctx) {
        let mut ended = [0u64; 4];
        for (e, w) in ended.iter_mut().zip(&net_page().ended) {
            *e = w.swap(0, Ordering::AcqRel);
        }
        let gone = |client: u64| ended[(client / 64) as usize % 4] & (1 << (client % 64)) != 0;
        for h in 0..self.socks.len() {
            if self.socks[h].as_ref().is_some_and(|s| gone(s.client)) {
                self.close(h);
            }
        }
        let (dead, live): (Vec<Pending>, Vec<Pending>) = self
            .pending
            .drain(..)
            .partition(|p| gone(client_of(p.badge)));
        self.pending = live;
        for p in dead {
            // Its reply cap died with it; this only frees the slot.
            ctx.respond(p.token, Response::err(Status::Closed));
        }
    }

    /// Runs the stack: frames in and out, waiting calls, timers. Then asks `devices` for an
    /// alarm at the next thing to do, if it is sooner than the one already asked.
    fn pump(&mut self, ctx: &mut Ctx) {
        if self.iface.is_none() || self.nic.is_none() {
            return;
        }
        // Looped frames (127.0.0.1) are received by running the stack again: no interrupt.
        for _ in 0..64 {
            self.pump_once(ctx);
            if !self.nic.as_ref().is_some_and(|n| n.has_looped()) {
                break;
            }
        }
        self.wake_armed();
        self.arm();
    }

    fn pump_once(&mut self, ctx: &mut Ctx) {
        let (Some(iface), Some(nic)) = (self.iface.as_mut(), self.nic.as_mut()) else {
            return;
        };
        iface.poll(instant(), nic, &mut self.sockets);
        self.dhcp_events();
        self.sntp();
        self.echo_replies(ctx);
        let at = now_us();
        let mut pending = core::mem::take(&mut self.pending);
        pending.retain_mut(|p| {
            let done = self.progress(p.badge, &mut p.wait).or_else(|| {
                p.deadline
                    .is_some_and(|d| d <= at)
                    .then(|| Response::err(Status::TimedOut))
            });
            match done {
                Some(r) => {
                    self.finish(p, &r);
                    ctx.respond(p.token, r);
                    false
                }
                None => true,
            }
        });
        pending.append(&mut self.pending);
        self.pending = pending;
        let (iface, nic) = (self.iface.as_mut().unwrap(), self.nic.as_mut().unwrap());
        // Data just written to sockets goes out now.
        iface.poll(instant(), nic, &mut self.sockets);
        let mut closing = core::mem::take(&mut self.closing);
        closing.retain(|&(handle, chunk, until)| {
            let st = self.sockets.get::<tcp::Socket>(handle).state();
            let done = matches!(st, tcp::State::Closed | tcp::State::TimeWait) || until <= at;
            if done {
                self.drop_tcp(handle, chunk);
            }
            !done
        });
        self.closing = closing;
    }

    /// A connect that failed or timed out frees its socket.
    fn finish(&mut self, p: &Pending, r: &Response) {
        if let Wait::Connect { h, .. } = p.wait
            && r.status != Status::Ok
            && let Some(Sock {
                kind: Kind::Tcp(handle, chunk),
                ..
            }) = self.socks[h].take()
        {
            self.drop_tcp(handle, chunk);
        }
    }

    fn arm(&mut self) {
        let at = now_us();
        let iface = self.iface.as_mut().unwrap();
        let stack = iface
            .poll_delay(instant(), &self.sockets)
            .map(|d| at + d.total_micros());
        // Looped frames left after `pump`'s rounds: run again at once.
        let looped = self
            .nic
            .as_ref()
            .is_some_and(|n| n.has_looped())
            .then_some(at + 1);
        let next = [stack, looped]
            .into_iter()
            .chain(self.pending.iter().map(|p| p.deadline))
            .chain(self.closing.iter().map(|c| Some(c.2)))
            .chain(
                self.ntp
                    .as_ref()
                    .map(|n| Some(n.deadline).filter(|&d| d != 0)),
            )
            .flatten()
            .min();
        let Some(next) = next else { return };
        if self.alarm.is_some_and(|a| a <= next && a > at) {
            return; // the alarm already asked comes first
        }
        let devices = libos::Handle::from_slot(abi::CAP_DEVICES);
        let delay = next.saturating_sub(at).max(1);
        if devices
            .call(Op::Control, abi::devices::ALARM, delay, 1)
            .is_ok()
        {
            self.alarm = Some(next);
        }
    }
}

/// Our address, then 127.0.0.1/8: smoltcp takes the first address as the source for other
/// networks, so the real one must come first.
fn apply(iface: &mut Interface, cidr: Ipv4Cidr, gw: Option<Ipv4Addr>) {
    iface.update_ip_addrs(|addrs| {
        addrs.clear();
        let _ = addrs.push(IpCidr::Ipv4(cidr));
        let _ = addrs.push(IpCidr::Ipv4(LOOPBACK));
    });
    match gw {
        Some(gw) => {
            let _ = iface.routes_mut().add_default_ipv4_route(gw);
        }
        None => {
            iface.routes_mut().remove_default_ipv4_route();
        }
    }
}

impl Handler for Net {
    fn request(&mut self, ctx: &mut Ctx, badge: u64, req: Request) -> Reply {
        let reply = match self.handle_request(ctx, badge, req) {
            Ok(r) => r,
            Err(s) => Reply::Now(Response::err(s)),
        };
        // A deferred call may be done at once (data already there).
        self.pump(ctx);
        reply
    }

    fn notified(&mut self, ctx: &mut Ctx, bits: u64) {
        if bits & abi::NOTIFY_IRQ != 0
            && let Some(nic) = &self.nic
        {
            // Clear the card's interrupt before acknowledging the line (it may be shared).
            nic.card.borrow_mut().ack_interrupt();
            ipc_buffer().seL4_IRQHandler_Ack(abi::CAP_IRQ as seL4_Word);
        }
        if bits & abi::NOTIFY_TIMER != 0 {
            self.alarm = None;
        }
        if bits & abi::NOTIFY_CLIENTS != 0 {
            self.forget_ended(ctx);
        }
        self.pump(ctx);
    }
}

type Static = (Ipv4Cidr, Option<Ipv4Addr>, Option<Ipv4Addr>);

/// Settings from `/etc/network`: `address = dhcp` (the default) or
/// `address = <ip>/<prefix>` with `gateway` and `dns`; `ntp = <host> [<host>...]` or `off`.
fn settings() -> (Option<Static>, Option<String>) {
    let text = libos::fs::read_to_string("/etc/network").unwrap_or_default();
    let mut ntp = Some(String::from(ntp::DEFAULT_SERVERS));
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if let Some(("ntp", value)) = line.split_once('=').map(|(k, v)| (k.trim(), v.trim())) {
            ntp = (value != "off").then(|| value.into());
        }
    }
    (static_config(&text), ntp)
}

fn static_config(text: &str) -> Option<Static> {
    let mut cidr = None;
    let (mut gw, mut dns) = (None, None);
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "address" if value == "dhcp" => return None,
            "address" => {
                let (a, p) = value.split_once('/')?;
                cidr = Some(Ipv4Cidr::new(a.parse().ok()?, p.parse().ok()?));
            }
            "gateway" => gw = value.parse().ok(),
            "dns" => dns = value.parse().ok(),
            "ntp" => {}
            _ => eprintln!("net: /etc/network: unknown key {:?}", key.trim()),
        }
    }
    Some((cidr?, gw, dns))
}

/// Finds the virtio-net card, maps it, and starts the driver.
fn start_card() -> Result<(nic::Card, u8, u16), String> {
    let mut list = [abi::PciInfo::default(); 32];
    let n = libos::sys::pci_devices(&mut list).unwrap_or(0);
    let dev = list[..n]
        .iter()
        .find(|d| d.vendor == 0x1af4 && matches!(d.device, 0x1000 | 0x1041))
        .ok_or_else(|| String::from("no virtio-net card on the PCIe bus"))?;
    let config = libos::sys::map_pci(dev.bdf, abi::init::PCI_CONFIG_BAR)
        .map_err(|e| alloc::format!("configuration page: {e:?}"))?;
    let mut bar_va = [0usize; 6];
    for (bar, slot) in bar_va.iter_mut().enumerate() {
        if dev.bar_len[bar] != 0
            && let Ok(va) = libos::sys::map_pci(dev.bdf, bar as u8)
        {
            virtio_net::add_bar(dev.bar[bar], va);
            *slot = va;
        }
    }
    let dma_pa = libos::sys::dma_alloc(abi::DMA_SIZE).map_err(|e| alloc::format!("DMA: {e:?}"))?;
    virtio_net::init_dma(abi::DMA, dma_pa, abi::DMA_SIZE);
    let mut root = PciRoot::new(virtio_net::Config { va: config });
    let function = DeviceFunction {
        bus: 0,
        device: (dev.bdf >> 3) as u8,
        function: (dev.bdf & 7) as u8,
    };
    let (bar, offset) = virtio_net::common_cfg(&virtio_net::Config { va: config })
        .ok_or_else(|| String::from("virtio: no common configuration"))?;
    let common = bar_va
        .get(bar as usize)
        .filter(|&&va| va != 0)
        .ok_or_else(|| String::from("virtio: common configuration in an unmapped BAR"))?
        + offset as usize;
    let transport = virtio_net::Transport {
        inner: PciTransport::new::<virtio_net::Hal, _>(&mut root, function)
            .map_err(|e| alloc::format!("virtio: {e:?}"))?,
        common,
    };
    // virtio_net_config: mac[6], then status (bit 0: link up).
    let status: u16 = transport.read_config_space(6).unwrap_or(1);
    // The line first, then the card's queues: once the card can interrupt, its driver must be
    // there to answer (the line may be shared with the disk, ADR-24).
    libos::sys::pci_irq(dev.irq).map_err(|e| alloc::format!("IRQ: {e:?}"))?;
    let card = nic::Card::new(transport, nic::BUF_LEN).map_err(|e| alloc::format!("{e:?}"))?;
    Ok((card, (status & 1) as u8, dev.irq))
}

fn main(_args: libos::Args) -> i64 {
    let dns = dns::Socket::new(&[], Vec::<Option<dns::DnsQuery>>::new());
    let icmp_buffer =
        || icmp::PacketBuffer::new(vec![icmp::PacketMetadata::EMPTY; 8], vec![0; 2048]);
    let mut sockets = SocketSet::new(vec![]);
    let dns = sockets.add(dns);
    let ident = (now_us() as u16) | 1;
    let mut icmp_socket = icmp::Socket::new(icmp_buffer(), icmp_buffer());
    let _ = icmp_socket.bind(icmp::Endpoint::Ident(ident));
    let icmp = sockets.add(icmp_socket);
    let chunks = (abi::DMA_SIZE - virtio_net::DRIVER_AREA) / (2 * TCP_BUF);
    let mut net = Net {
        nic: None,
        iface: None,
        sockets,
        socks: (0..MAX_SOCKETS).map(|_| None).collect(),
        chunks: Chunks {
            base: abi::DMA + virtio_net::DRIVER_AREA,
            used: vec![false; chunks],
        },
        closing: Vec::new(),
        pending: Vec::new(),
        dhcp: None,
        dns,
        icmp,
        ident,
        info: abi::NetInfo::default(),
        alarm: None,
        next_port: Cell::new(EPHEMERAL + (now_us() % 1000) as u16),
        ntp: None,
        armed: Vec::new(),
    };
    // Read before taking the interrupt line: from then on net must never wait for fs, which may
    // be waiting for the disk's interrupt on the same line, that net would have to acknowledge.
    let (settings, ntp_server) = settings();
    net.ntp = ntp_server.and_then(|s| ntp::Ntp::new(&s));
    match start_card() {
        Ok((mut card, link, irq)) => {
            let mac = card.mac_address();
            card.enable_interrupts();
            let mut nic = Nic::new(card, mac);
            let mut config = Config::new(HardwareAddress::Ethernet(EthernetAddress(mac)));
            let mut seed = [0u8; 8];
            let _ = libos::random(&mut seed);
            config.random_seed = u64::from_le_bytes(seed);
            let mut iface = Interface::new(config, &mut nic, instant());
            iface.update_ip_addrs(|a| {
                let _ = a.push(IpCidr::Ipv4(LOOPBACK));
            });
            net.info.mac = mac;
            net.info.link = link;
            println!(
                "net: virtio-net {}, link {}, irq {irq}, {chunks} TCP buffers",
                EthernetAddress(mac),
                if link == 1 { "up" } else { "down" }
            );
            net.nic = Some(nic);
            net.iface = Some(iface);
            match settings {
                Some((cidr, gw, dns)) => {
                    apply(net.iface.as_mut().unwrap(), cidr, gw);
                    net.info.config = 2;
                    net.set_addresses(cidr, gw, dns);
                    println!("net: {cidr} (static)");
                }
                None => net.dhcp = Some(net.sockets.add(dhcpv4::Socket::new())),
            }
            // The first run of the stack (DHCP starts) comes with this alarm.
            let devices = libos::Handle::from_slot(abi::CAP_DEVICES);
            let _ = devices.call(Op::Control, abi::devices::ALARM, 1, 1);
        }
        Err(e) => eprintln!("net: {e}; sockets will fail"),
    }
    server::run_owing(&mut net, Some(&net_page().waiting))
}
