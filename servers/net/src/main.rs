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

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::Cell;
use core::net::{Ipv4Addr, Ipv6Addr};
use core::sync::atomic::Ordering;

use libos::sel4::{seL4_IPCBuffer, seL4_Word};
use libos::{eprintln, println};
use server::{Ctx, Handler, Op, Reply, Request, Response, Status, Token};
use smoltcp::iface::{Config, Interface, PollResult, SocketHandle, SocketSet};
use smoltcp::socket::{dhcpv4, dns, icmp, raw, tcp, udp};
use smoltcp::time::Instant;
use smoltcp::wire::{
    DnsQueryType, EthernetAddress, HardwareAddress, IpAddress, IpCidr, IpEndpoint, IpProtocol,
    IpVersion, Ipv4Cidr, Ipv6Cidr,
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
/// An echo waits this long (Linux waits 10 s); the first one to a new loopback address takes
/// about 2 s.
const PING_MS: u64 = 5_000;
/// `ping -s`: payload bytes at most, so that the echo is not fragmented: smoltcp 0.14 sends no
/// IPv6 fragments, and its IPv4 fragments of ICMP carry a checksum over its whole fragment
/// buffer (wrong after the first such packet;
const PING_MAX: usize = 1472;
const PING_MAX_V6: usize = 1452;
/// UDP over IPv6: smoltcp sends no IPv6 fragments, so a larger datagram is refused.
const UDP_MAX_V6: usize = 1452;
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

/// IPv6 loopback.
const LOOPBACK6: Ipv6Cidr = Ipv6Cidr::new(Ipv6Addr::LOCALHOST, 128);
/// Happy eyeballs (RFC 8305): the next address is tried this long after the last one started.
const ATTEMPT_DELAY_US: u64 = 250_000;

fn sock_addr(e: IpEndpoint) -> abi::SockAddr {
    let mut raw = abi::SockAddr {
        port: e.port,
        ..abi::SockAddr::default()
    };
    match e.addr {
        IpAddress::Ipv4(a) => {
            raw.family = 4;
            raw.addr[..4].copy_from_slice(&a.octets());
        }
        IpAddress::Ipv6(a) => {
            raw.family = 6;
            raw.addr = a.octets();
        }
    }
    raw
}

/// The `SockAddr` at session offset `at`.
fn read_addr_at(shm: &[u8], at: usize) -> Result<IpEndpoint, Status> {
    let size = core::mem::size_of::<abi::SockAddr>();
    if at + size > shm.len() {
        return Err(Status::TooLarge);
    }
    // SAFETY: SockAddr is plain repr(C) data, inside the region (checked above).
    let raw = unsafe {
        shm.as_ptr()
            .add(at)
            .cast::<abi::SockAddr>()
            .read_unaligned()
    };
    let addr = match raw.family {
        4 => IpAddress::Ipv4(Ipv4Addr::new(
            raw.addr[0],
            raw.addr[1],
            raw.addr[2],
            raw.addr[3],
        )),
        6 => IpAddress::Ipv6(Ipv6Addr::from(raw.addr)),
        _ => return Err(Status::BadRequest),
    };
    Ok(IpEndpoint::new(addr, raw.port))
}

fn read_addr(shm: &[u8]) -> Result<IpEndpoint, Status> {
    read_addr_at(shm, 0)
}

fn is_loopback(a: IpAddress) -> bool {
    match a {
        IpAddress::Ipv4(a) => LOOPBACK.contains_addr(&a),
        IpAddress::Ipv6(a) => a.is_loopback(),
    }
}

/// The state of connect attempt `i` (0: the socket's own, then `more`).
fn attempt_state(
    set: &SocketSet,
    first: SocketHandle,
    more: &[(SocketHandle, usize)],
    i: usize,
) -> tcp::State {
    let s = if i == 0 { first } else { more[i - 1].0 };
    set.get::<tcp::Socket>(s).state()
}

/// The link-local address from a MAC address (EUI-64, RFC 4291).
fn link_local(mac: [u8; 6]) -> Ipv6Cidr {
    let mut a = [0u8; 16];
    a[..2].copy_from_slice(&[0xfe, 0x80]);
    a[8..11].copy_from_slice(&[mac[0] ^ 2, mac[1], mac[2]]);
    a[11..13].copy_from_slice(&[0xff, 0xfe]);
    a[13..].copy_from_slice(&mac[3..]);
    Ipv6Cidr::new(Ipv6Addr::from(a), 64)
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
    /// UDP: where it last sent, and whether that peer answered "port unreachable"
    /// (the next receive fails with `Refused`).
    peer: Option<IpEndpoint>,
    refused: bool,
}

impl Sock {
    fn new(client: u64, kind: Kind) -> Sock {
        Sock {
            client,
            kind,
            timeout: None,
            nonblocking: false,
            read_shut: false,
            peer: None,
            refused: false,
        }
    }
}

enum Wait {
    /// Happy eyeballs: attempt `i` uses `remotes[i]`; attempt 0 is the socket's own,
    /// later ones get their own sockets (`more`). The first one connected wins.
    Connect {
        h: usize,
        remotes: Vec<IpEndpoint>,
        /// Attempts started, and when the last one started (µs).
        next: usize,
        last: u64,
        more: Vec<(SocketHandle, usize)>,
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
    /// AAAA first (when this machine has a routable IPv6 address), then A.
    Resolve {
        name: String,
        query: Option<dns::QueryHandle>,
        tries: u8,
        aaaa: bool,
        found: Vec<IpAddress>,
    },
    Ping {
        addr: IpAddress,
        seq: u16,
        /// Payload bytes and hop limit (`ping -s`, `-t`).
        size: usize,
        ttl: Option<u8>,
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
    /// On the heap: with IPv6 and fragment buffers it is too big for the 64 KiB stack.
    iface: Option<Box<Interface>>,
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
    /// Copies of ICMP and ICMPv6 packets: errors for UDP sockets, RDNSS in routers' adverts.
    raw4: SocketHandle,
    raw6: SocketHandle,
    /// The interface's addresses when `note_ipv6` last looked.
    addrs: Vec<IpCidr>,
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

    /// An IPv6 address beyond link-local and loopback (SLAAC or static): the IPv6 Internet.
    fn ipv6_routable(&self) -> bool {
        self.iface.as_ref().is_some_and(|i| {
            i.ip_addrs().iter().any(|a| match a {
                IpCidr::Ipv6(c) => {
                    !c.address().is_unicast_link_local() && !c.address().is_loopback()
                }
                IpCidr::Ipv4(_) => false,
            })
        })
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
                (if s.can_recv() || sock.refused {
                    READ
                } else {
                    0
                }) | (if s.can_send() { WRITE } else { 0 })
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
                // `offset` = how many addresses (0: one), tried in turn (happy eyeballs).
                let size = core::mem::size_of::<abi::SockAddr>();
                let n = (req.offset as usize).clamp(1, 8);
                let remotes = (0..n)
                    .map(|i| read_addr_at(shm, i * size))
                    .collect::<Result<Vec<_>, _>>()?;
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
                    remotes,
                    next: 0,
                    last: 0,
                    more: Vec::new(),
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
                let to = read_addr(shm)?;
                if matches!(to.addr, IpAddress::Ipv6(_)) && n > UDP_MAX_V6 {
                    return Err(Status::TooLarge);
                }
                let sock = self.sock(badge, h)?;
                let Kind::Udp(handle) = sock.kind else {
                    return Err(Status::BadHandle);
                };
                sock.peer = Some(to);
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
                if let Ok(a) = name
                    .trim_matches(|c| c == '[' || c == ']')
                    .parse::<Ipv6Addr>()
                {
                    write_addr(shm, 0, IpEndpoint::new(IpAddress::Ipv6(a), 0));
                    return now(Reply::Now(Response::ok(1)));
                }
                let wait = Wait::Resolve {
                    name: name.into(),
                    query: None,
                    tries: 0,
                    aaaa: self.ipv6_routable(),
                    found: Vec::new(),
                };
                Ok(self.defer(ctx, badge, wait, Some(CONNECT_MS * 1000)))
            }
            abi::net::PING => {
                let size = ((req.len >> 16) & 0xffff) as usize;
                let addr = read_addr(shm)?.addr;
                let max = match addr {
                    IpAddress::Ipv4(_) => PING_MAX,
                    IpAddress::Ipv6(_) => PING_MAX_V6,
                };
                if size > max {
                    return Err(Status::TooLarge);
                }
                let wait = Wait::Ping {
                    addr,
                    seq: req.len as u16,
                    size,
                    ttl: ((req.len >> 32) as u8 != 0).then_some((req.len >> 32) as u8),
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
        match wait {
            Wait::Connect {
                h,
                remotes,
                next,
                last,
                more,
            } => {
                let Some(Sock {
                    kind: Kind::Tcp(first, first_chunk),
                    ..
                }) = self.socks[*h]
                else {
                    return Some(Response::err(Status::Closed));
                };
                let at = now_us();
                // Start the next attempt: the first at once, later ones 250 ms after the last, or
                // at once when every attempt so far failed.
                let all_failed = (0..*next)
                    .all(|i| attempt_state(&self.sockets, first, more, i) == tcp::State::Closed);
                if *next < remotes.len()
                    && (*next == 0 || all_failed || at >= *last + ATTEMPT_DELAY_US)
                {
                    let remote = remotes[*next];
                    let usable = match remote.addr {
                        IpAddress::Ipv4(_) => configured || is_loopback(remote.addr),
                        IpAddress::Ipv6(a) => {
                            a.is_loopback() || a.is_unicast_link_local() || self.ipv6_routable()
                        }
                    };
                    if !usable
                        && *next == 0
                        && remotes.len() == 1
                        && matches!(remote.addr, IpAddress::Ipv4(_))
                    {
                        return None; // no IPv4 address yet (DHCP): wait for it
                    }
                    let socket = if *next == 0 {
                        Some(first)
                    } else {
                        self.new_tcp().ok().map(|(s, c)| {
                            more.push((s, c));
                            s
                        })
                    };
                    if let Some(socket) = socket {
                        let port = self.port();
                        let iface = self.iface.as_mut().unwrap();
                        let started = usable
                            && self
                                .sockets
                                .get_mut::<tcp::Socket>(socket)
                                .connect(iface.context(), remote, port)
                                .is_ok();
                        if !started {
                            self.sockets.get_mut::<tcp::Socket>(socket).abort();
                        }
                        *next += 1;
                        *last = at;
                    }
                }
                let winner = (0..*next).find(|&i| {
                    attempt_state(&self.sockets, first, more, i) == tcp::State::Established
                });
                if let Some(w) = winner {
                    // The winner becomes the socket's own; every other attempt goes.
                    let losers: Vec<(SocketHandle, usize)> = core::iter::once((first, first_chunk))
                        .chain(more.iter().copied())
                        .enumerate()
                        .filter(|&(i, _)| i != w)
                        .map(|(_, a)| a)
                        .collect();
                    let won = if w == 0 {
                        (first, first_chunk)
                    } else {
                        more[w - 1]
                    };
                    more.clear();
                    for (s, c) in losers {
                        self.sockets.get_mut::<tcp::Socket>(s).abort();
                        self.drop_tcp(s, c);
                    }
                    if let Some(sock) = self.socks[*h].as_mut() {
                        sock.kind = Kind::Tcp(won.0, won.1);
                    }
                    return Some(Response::ok(*h as u64 + 1));
                }
                let failed = (0..*next)
                    .all(|i| attempt_state(&self.sockets, first, more, i) == tcp::State::Closed);
                (*next == remotes.len() && failed).then_some(Response::err(Status::Refused))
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
                let Some(sock) = self.socks[*h].as_mut() else {
                    return Some(Response::err(Status::Closed));
                };
                let Kind::Udp(handle) = sock.kind else {
                    return Some(Response::err(Status::Closed));
                };
                if core::mem::take(&mut sock.refused) {
                    return Some(Response::err(Status::Refused));
                }
                let socket = self.sockets.get_mut::<udp::Socket>(handle);
                let d = abi::net::DATA;
                let (n, meta) = socket.recv_slice(&mut shm[d..d + *room]).ok()?;
                write_addr(shm, 0, meta.endpoint);
                Some(Response::ok(n as u64))
            }
            Wait::Resolve {
                name,
                query,
                tries,
                aaaa,
                found,
            } => {
                if self.info.dns == 0 && self.info.dns6 == [0; 16] {
                    return None;
                }
                loop {
                    let iface = self.iface.as_mut().unwrap();
                    let socket = self.sockets.get_mut::<dns::Socket>(self.dns);
                    let kind = if *aaaa {
                        DnsQueryType::Aaaa
                    } else {
                        DnsQueryType::A
                    };
                    let q = match *query {
                        Some(q) => q,
                        None => match socket.start_query(iface.context(), name.as_str(), kind) {
                            Ok(q) => {
                                *query = Some(q);
                                q
                            }
                            Err(_) => return Some(Response::err(Status::BadRequest)),
                        },
                    };
                    let done = match socket.get_query_result(q) {
                        Ok(addrs) => {
                            found.extend(addrs.iter().copied());
                            true
                        }
                        Err(dns::GetQueryResultError::Pending) => return None,
                        // No AAAA record is common: go on with A at once.
                        Err(_) if *aaaa => true,
                        Err(_) => {
                            // The slot is free again. The NAT's resolver fails now and then: ask
                            // again, three times in all.
                            *query = None;
                            *tries += 1;
                            *tries >= 3
                        }
                    };
                    if !done {
                        return None;
                    }
                    *query = None;
                    if *aaaa {
                        *aaaa = false; // then A, at once
                        continue;
                    }
                    if found.is_empty() {
                        return Some(Response::err(Status::NotFound));
                    }
                    let size = core::mem::size_of::<abi::SockAddr>();
                    let n = found.len().min(shm.len() / size);
                    for (i, a) in found.iter().take(n).enumerate() {
                        write_addr(shm, i * size, IpEndpoint::new(*a, 0));
                    }
                    return Some(Response::ok(n as u64));
                }
            }
            Wait::Ping {
                addr,
                seq,
                size,
                ttl,
                sent,
            } => {
                let ready = match addr {
                    IpAddress::Ipv4(_) => configured || is_loopback(*addr),
                    IpAddress::Ipv6(_) => true,
                };
                if sent.is_none() && ready {
                    let socket = self.sockets.get_mut::<icmp::Socket>(self.icmp);
                    socket.set_hop_limit(*ttl);
                    // An echo request: type, code, checksum (smoltcp fills it in), ident, seq.
                    let kind = if matches!(addr, IpAddress::Ipv4(_)) {
                        8
                    } else {
                        128
                    };
                    if let Ok(buf) = socket.send(8 + *size, *addr) {
                        buf[..8].copy_from_slice(&[kind, 0, 0, 0, 0, 0, 0, 0]);
                        buf[4..6].copy_from_slice(&self.ident.to_be_bytes());
                        buf[6..8].copy_from_slice(&seq.to_be_bytes());
                        buf[8..].fill(0x5a);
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
            let Ok((data, from)) = socket.recv() else {
                return;
            };
            let at = now_us();
            // An echo reply (ICMP 0, ICMPv6 129): ident and sequence number.
            let reply = if matches!(from, IpAddress::Ipv4(_)) {
                0
            } else {
                129
            };
            // Our own echo requests (pinging this machine) come here too: smoltcp answers them
            // (`auto-icmp-echo-reply`); skip them.
            if data.len() < 8 || data[0] != reply {
                continue;
            }
            let ident = u16::from_be_bytes([data[4], data[5]]);
            let seq_no = u16::from_be_bytes([data[6], data[7]]);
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

    /// ICMP and ICMPv6 copies (raw sockets): "port unreachable" for a UDP socket's last peer
    ///, and the DNS server in a router's advertisement (RDNSS, RFC 8106).
    fn icmp_copies(&mut self) {
        let mut packet = [0u8; 1500];
        while let Ok(n) = self
            .sockets
            .get_mut::<raw::Socket>(self.raw4)
            .recv_slice(&mut packet)
        {
            // IPv4 header, then ICMP 3/3 (port unreachable) quoting our IPv4 + UDP headers.
            let p = &packet[..n];
            let ihl = (p.first().copied().unwrap_or(0) & 15) as usize * 4;
            let Some(icmp) = p.get(ihl..).filter(|i| i.len() >= 8 + 20 + 8) else {
                continue;
            };
            if icmp[0] == 3 && icmp[1] == 3 {
                let inner = &icmp[8..];
                let ihl2 = (inner[0] & 15) as usize * 4;
                if let Some(udp) = inner.get(ihl2..ihl2 + 8) {
                    let to = Ipv4Addr::new(inner[16], inner[17], inner[18], inner[19]);
                    let (from_port, to_port) = (
                        u16::from_be_bytes([udp[0], udp[1]]),
                        u16::from_be_bytes([udp[2], udp[3]]),
                    );
                    self.udp_refused(from_port, IpEndpoint::new(IpAddress::Ipv4(to), to_port));
                }
            }
        }
        while let Ok(n) = self
            .sockets
            .get_mut::<raw::Socket>(self.raw6)
            .recv_slice(&mut packet)
        {
            let p = &packet[..n];
            // IPv6 header (40 bytes; no extension headers expected here), then ICMPv6.
            let Some(icmp) = p.get(40..).filter(|i| i.len() >= 8) else {
                continue;
            };
            match (icmp[0], icmp[1]) {
                (1, 4) if icmp.len() >= 8 + 40 + 8 => {
                    // Port unreachable, quoting our IPv6 + UDP headers.
                    let inner = &icmp[8..];
                    let to = Ipv6Addr::from(<[u8; 16]>::try_from(&inner[24..40]).unwrap());
                    let udp = &inner[40..48];
                    let (from_port, to_port) = (
                        u16::from_be_bytes([udp[0], udp[1]]),
                        u16::from_be_bytes([udp[2], udp[3]]),
                    );
                    self.udp_refused(from_port, IpEndpoint::new(IpAddress::Ipv6(to), to_port));
                }
                (134, 0) => {
                    // Router advertisement: options from byte 16; RDNSS is type 25.
                    let mut opts = &icmp[16.min(icmp.len())..];
                    while opts.len() >= 8 {
                        let len = opts[1] as usize * 8;
                        if len == 0 || len > opts.len() {
                            break;
                        }
                        if opts[0] == 25 && len >= 24 {
                            let dns = <[u8; 16]>::try_from(&opts[8..24]).unwrap();
                            if dns != self.info.dns6 {
                                self.info.dns6 = dns;
                                self.update_dns();
                            }
                        }
                        opts = &opts[len..];
                    }
                }
                _ => {}
            }
        }
    }

    /// A UDP socket on `port` whose last peer `to` refused: its next receive fails.
    fn udp_refused(&mut self, port: u16, to: IpEndpoint) {
        for sock in self.socks.iter_mut().flatten() {
            if let Kind::Udp(handle) = sock.kind
                && self.sockets.get::<udp::Socket>(handle).endpoint().port == port
                && sock.peer == Some(to)
            {
                sock.refused = true;
            }
        }
    }

    /// DNS servers: DHCP's (or static) IPv4 one, then the routers' IPv6 one.
    fn update_dns(&mut self) {
        let mut servers: Vec<IpAddress> = Vec::new();
        if self.info.dns != 0 {
            servers.push(ip(self.info.dns));
        }
        if self.info.dns6 != [0; 16] {
            servers.push(IpAddress::Ipv6(Ipv6Addr::from(self.info.dns6)));
        }
        self.sockets
            .get_mut::<dns::Socket>(self.dns)
            .update_servers(&servers);
    }

    /// `NetInfo`'s IPv6 addresses, and the device's list for looping its own NDP back.
    fn note_ipv6(&mut self) {
        let Some(iface) = self.iface.as_ref() else {
            return;
        };
        // Only when the addresses changed (SLAAC, DHCP): this runs on every pass of the stack.
        if self.addrs.as_slice() == iface.ip_addrs() {
            return;
        }
        self.addrs = iface.ip_addrs().to_vec();
        let mut ip6 = [[0u8; 16]; 4];
        let mut prefix6 = [0u8; 4];
        let mut own = Vec::new();
        for a in iface.ip_addrs() {
            if let IpCidr::Ipv6(c) = a {
                own.push(c.address().octets());
                if !c.address().is_loopback() && own.len() <= 5 {
                    let i = (0..4).find(|&i| ip6[i] == [0; 16]).unwrap_or(3);
                    ip6[i] = c.address().octets();
                    prefix6[i] = c.prefix_len();
                }
            }
        }
        (self.info.ip6, self.info.prefix6) = (ip6, prefix6);
        if let Some(nic) = &self.nic {
            nic.set_ip6(own);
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
                    a.retain(|a| matches!(a, IpCidr::Ipv6(_)));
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
        self.update_dns();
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
                    Ok(addrs) => {
                        n.addr = addrs.iter().find_map(|a| match a {
                            IpAddress::Ipv4(a) => Some(*a),
                            IpAddress::Ipv6(_) => None,
                        })
                    }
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
        // Looped frames (127.0.0.1) are received by running the stack again: no interrupt. So
        // are fragments (smoltcp sends one per run and asks to run again at once), and data
        // that the last poll of a run brought in.
        for _ in 0..256 {
            let changed = self.pump_once(ctx);
            let looped = self.nic.as_ref().is_some_and(|n| n.has_looped());
            let now = self
                .iface
                .as_mut()
                .and_then(|i| i.poll_delay(instant(), &self.sockets))
                .is_some_and(|d| d.total_micros() == 0);
            if !looped && !now && !changed {
                break;
            }
        }
        self.wake_armed();
        self.arm();
    }

    /// One run of the stack and of the waiting calls; `true` if its last poll changed a
    /// socket (data that arrived then, from loopback, waits for the next run).
    fn pump_once(&mut self, ctx: &mut Ctx) -> bool {
        let (Some(iface), Some(nic)) = (self.iface.as_mut(), self.nic.as_mut()) else {
            return false;
        };
        iface.poll(instant(), nic, &mut self.sockets);
        self.dhcp_events();
        self.icmp_copies();
        self.note_ipv6();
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
        let changed =
            iface.poll(instant(), nic, &mut self.sockets) == PollResult::SocketStateChanged;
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
        changed
    }

    /// A connect that failed or timed out frees its socket.
    fn finish(&mut self, p: &Pending, r: &Response) {
        if let Wait::Connect { more, .. } = &p.wait {
            for &(s, c) in more {
                self.sockets.get_mut::<tcp::Socket>(s).abort();
                self.drop_tcp(s, c);
            }
        }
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
            .chain(self.pending.iter().map(|p| match &p.wait {
                Wait::Connect {
                    remotes,
                    next,
                    last,
                    ..
                } if *next < remotes.len() => Some(*last + ATTEMPT_DELAY_US),
                _ => None,
            }))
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
        addrs.retain(|a| matches!(a, IpCidr::Ipv6(_)));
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
    let mut net = setup();
    server::run_owing(&mut *net, Some(&net_page().waiting))
}

/// Everything before the event loop, in its own frame: building the interface and the card
/// takes tens of KiB of stack, which the loop must not keep (net has 64 KiB).
#[inline(never)]
fn setup() -> Box<Net> {
    let dns = dns::Socket::new(&[], Vec::<Option<dns::DnsQuery>>::new());
    let icmp_buffer =
        || icmp::PacketBuffer::new(vec![icmp::PacketMetadata::EMPTY; 8], vec![0; 2 * PING_MAX]);
    let mut sockets = SocketSet::new(vec![]);
    let dns = sockets.add(dns);
    let ident = (now_us() as u16) | 1;
    let mut icmp_socket = icmp::Socket::new(icmp_buffer(), icmp_buffer());
    let _ = icmp_socket.bind(icmp::Endpoint::Ident(ident));
    let icmp = sockets.add(icmp_socket);
    let raw_buffer = || raw::PacketBuffer::new(vec![raw::PacketMetadata::EMPTY; 4], vec![0; 4096]);
    let raw4 = sockets.add(raw::Socket::new(
        Some(IpVersion::Ipv4),
        Some(IpProtocol::Icmp),
        raw_buffer(),
        raw_buffer(),
    ));
    let raw6 = sockets.add(raw::Socket::new(
        Some(IpVersion::Ipv6),
        Some(IpProtocol::Icmpv6),
        raw_buffer(),
        raw_buffer(),
    ));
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
        raw4,
        raw6,
        addrs: Vec::new(),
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
            config.slaac = true;
            let mut iface = Box::new(Interface::new(config, &mut nic, instant()));
            iface.update_ip_addrs(|a| {
                let _ = a.push(IpCidr::Ipv4(LOOPBACK));
                let _ = a.push(IpCidr::Ipv6(link_local(mac)));
                let _ = a.push(IpCidr::Ipv6(LOOPBACK6));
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
    Box::new(net)
}
