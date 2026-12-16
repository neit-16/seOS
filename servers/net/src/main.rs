//! `net` (ADR-24): the virtio-net card's driver and the TCP/IP stack (smoltcp) in
//! one process (ADR-3). Sockets are handles (ADR-9): `read`, `write` and `close` as for files,
//! the rest are `control` codes (`abi::net`, `docs/ipc/net.md`). Calls that must wait
//! (connect, accept, a read with no data, DNS, ping) get deferred replies. The stack's timers
//! are one `devices::ALARM` at its next deadline: nothing runs while the network is idle.
#![no_std]
#![no_main]

extern crate alloc;

mod filter;
mod nic;
mod ntp;
mod resolver;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::Cell;
use core::net::{Ipv4Addr, Ipv6Addr};
use core::sync::atomic::Ordering;

use libos::{eprintln, println};
use server::{Ctx, Handler, Op, Reply, Request, Response, Status};
use smoltcp::iface::{Config, Interface, PollResult, SocketHandle, SocketSet};
use smoltcp::socket::{dhcpv4, icmp, raw, tcp, udp};
use smoltcp::time::Instant;
use smoltcp::wire::{
    EthernetAddress, HardwareAddress, IpAddress, IpCidr, IpEndpoint, IpProtocol, IpVersion,
    Ipv4Cidr, Ipv6Cidr,
};

use nic::Nic;

libos::entry!(main);

/// Each TCP socket's buffers: 16 KiB each way (the plan's budget).
const TCP_BUF: usize = 16 << 10;
/// TCP buffer pairs: 52 (what fitted beside the card's driver in a 2 MiB DMA region before
///), or `tcp_buffers=` (headless builds). Allocated once at start.
static TCP_CHUNKS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(52);

fn tcp_chunks() -> usize {
    TCP_CHUNKS.load(core::sync::atomic::Ordering::Relaxed)
}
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
/// buffer (wrong after the first such packet).
const PING_MAX: usize = 1472;
const PING_MAX_V6: usize = 1452;
/// UDP over IPv6: smoltcp sends no IPv6 fragments, so a larger datagram is refused.
const UDP_MAX_V6: usize = 1452;
/// A closed TCP socket keeps its buffers this long to send what is left and its FIN.
const LINGER_MS: u64 = 10_000;
/// A closing socket whose peer has closed too (CLOSING, LAST-ACK) waits this long for its ACKs.
const FIN_LINGER_MS: u64 = 2_000;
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

/// mDNS's groups (RFC 6762).
const MDNS_V4: IpAddress = IpAddress::Ipv4(Ipv4Addr::new(224, 0, 0, 251));
const MDNS_V6: IpAddress = IpAddress::Ipv6(Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0xfb));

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

/// Puts a plain `repr(C)` record at session offset `at` (callers check that it fits).
fn put_struct<T: Copy>(shm: &mut [u8], at: usize, v: &T) {
    assert!(at + core::mem::size_of::<T>() <= shm.len());
    // SAFETY: inside the region (asserted); T is plain data, written unaligned.
    unsafe { shm.as_mut_ptr().add(at).cast::<T>().write_unaligned(*v) }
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
        // SAFETY: chunk `i` is inside the buffers' region (leaked at start, never freed) and
        // handed to one socket at a time; it is given back only after that socket was removed.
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
    /// Its user, and whether it is a daemon (`ipc::may_take_net`).
    uid: u64,
    daemon: bool,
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

/// A client, its user, and whether it is a daemon.
type Who = (u64, u64, bool);

fn who(badge: u64) -> Who {
    (
        client_of(badge),
        ipc::badge_uid(badge),
        ipc::badge_daemon(badge),
    )
}

impl Sock {
    fn new((client, uid, daemon): Who, kind: Kind) -> Sock {
        Sock {
            client,
            uid,
            daemon,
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
    /// A name: `resolver::Job`.
    Resolve {
        job: resolver::Job,
    },
    /// `traceroute`: one probe with hop limit `ttl`; `probe` names what ICMP quotes
    /// back (our UDP port, or the echo's sequence number).
    Trace {
        dst: IpEndpoint,
        ttl: u8,
        probe: Probe,
        udp: Option<SocketHandle>,
        sent: Option<u64>,
    },
    /// `capture`: frames to hand over (deferred while none are there).
    CaptureRead,
    /// a packet-filter plugin waiting for its next batch (`filter.rs`).
    Filter,
    Ping {
        addr: IpAddress,
        seq: u16,
        /// Payload bytes and hop limit (`ping -s`, `-t`).
        size: usize,
        ttl: Option<u8>,
        sent: Option<u64>,
    },
}

/// What an ICMP error or echo reply quotes back for a `traceroute` probe.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Probe {
    Udp(u16),
    Echo(u16),
}

/// A client's call that waits (ADR-50: no caller is kept waiting): answered `Pending`, worked
/// on by `pump`, and its `result` given to the same request asked again (`key`). One per
/// client (programs ask one thing at a time).
struct Pending {
    badge: u64,
    wait: Wait,
    /// When it fails with `TimedOut` (µs).
    deadline: Option<u64>,
    /// The request: op, handle, offset, length.
    key: [u64; 4],
    result: Option<Response>,
}

struct Net {
    nic: Option<Nic>,
    /// On the heap: with IPv6 and fragment buffers it is too big for the 64 KiB stack.
    iface: Option<Box<Interface>>,
    sockets: SocketSet<'static>,
    socks: Vec<Option<Sock>>,
    chunks: Chunks,
    /// Closed TCP sockets sending their last data: socket, chunk, when to drop them anyway.
    /// Closed TCP sockets waiting for their last ACKs: until when, and whose buffer it still is.
    closing: Vec<(SocketHandle, usize, u64, Who)>,
    /// When `note_no_buffers` last spoke (µs).
    no_buffers_noted: u64,
    pending: Vec<Pending>,
    /// The request being handled, for `defer` (`Pending::key`).
    asking: [u64; 4],
    dhcp: Option<SocketHandle>,
    /// eth1...: their DHCP and addresses (index `k - 1` for eth`k`). They give an
    /// address in the card's network; the gateway and DNS stay eth0's.
    links: Vec<LinkDhcp>,
    resolver: resolver::Settings,
    cache: resolver::Cache,
    /// DHCP's domain (option 15), searched after `/etc/resolver`'s.
    dhcp_domain: Option<String>,
    /// `/etc/hostname` (or `HOSTNAME`): DHCP's option 12, mDNS (`<name>.local`).
    hostname: String,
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
    /// mDNS: the responder's socket on port 5353, in 224.0.0.251 and ff02::fb.
    mdns: SocketHandle,
    /// Answers to `traceroute` probes (from the raw ICMP copies): probe, kind, who, when (µs).
    traces: Vec<(Probe, u64, IpAddress, u64)>,
    /// The sequence number of the next ICMP `traceroute` probe.
    trace_seq: u16,
}

/// DHCP for eth`k` (k > 0) on an interface of its own (`nic::LinkDevice`): smoltcp gives DHCP's
/// answers to the first DHCP socket of an interface only. shortcut: it renews by broadcast
/// (rebinding) only, as it has no address to answer ARP with; fine for leases of hours.
struct LinkDhcp {
    iface: Box<Interface>,
    sockets: SocketSet<'static>,
    dhcp: SocketHandle,
    addr: Option<Ipv4Cidr>,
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

    /// A global IPv6 address: not only site-local (fec0::/10, QEMU's) or unique local
    /// (fc00::/7), which reach no farther than their network. Without one, IPv4 addresses are
    /// tried first (RFC 6724's "prefer matching scope"): QEMU's NAT gives fec0::/64 but takes
    /// no IPv6 to the Internet, and every connection to a host with both waited for two IPv6
    /// attempts (500 ms).
    fn ipv6_global(&self) -> bool {
        self.iface.as_ref().is_some_and(|i| {
            i.ip_addrs().iter().any(|a| match a {
                IpCidr::Ipv6(c) => {
                    let s = c.address().segments()[0];
                    !c.address().is_unicast_link_local()
                        && !c.address().is_loopback()
                        && s & 0xffc0 != 0xfec0
                        && s & 0xfe00 != 0xfc00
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

    /// Sockets and TCP buffers: in all, `who`'s own, and its user's.
    fn held(&self, (client, uid, _): Who) -> [usize; 6] {
        let mut n = [0; 6];
        let mut count = |c: u64, u: u64, socks: usize, chunks: usize| {
            n[0] += socks;
            n[3] += chunks;
            if c == client {
                n[1] += socks;
                n[4] += chunks;
            }
            if u == uid {
                n[2] += socks;
                n[5] += chunks;
            }
        };
        for s in self.socks.iter().flatten() {
            let chunks = match &s.kind {
                Kind::Tcp(..) => 1,
                Kind::Listen(_, ready) => ready.len(),
                Kind::Udp(_) => 0,
            };
            count(s.client, s.uid, 1, chunks);
        }
        for &(_, _, _, (c, u, _)) in &self.closing {
            count(c, u, 0, 1);
        }
        n
    }

    fn add_sock(&mut self, sock: Sock) -> Result<u64, Status> {
        let [used, mine, users, ..] = self.held((sock.client, sock.uid, sock.daemon));
        if !ipc::may_take_net(MAX_SOCKETS, used, mine, users, sock.uid, sock.daemon) {
            return Err(Status::NoMemory);
        }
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
        let next = if p == u16::MAX { EPHEMERAL } else { p + 1 };
        self.next_port.set(next);
        net_page().next_port.store(next as u32, Ordering::Relaxed);
        p
    }

    fn port_in_use(&self, port: u16) -> bool {
        self.socks.iter().flatten().any(|s| match &s.kind {
            Kind::Listen(p, _) => *p == port,
            Kind::Udp(h) => self.sockets.get::<udp::Socket>(*h).endpoint().port == port,
            Kind::Tcp(..) => false,
        })
    }

    /// A TCP socket with a buffer, for `who` (within its share: `ipc::may_take_net`).
    fn new_tcp(&mut self, who: Who) -> Result<(SocketHandle, usize), Status> {
        let [.., used, mine, users] = self.held(who);
        if !ipc::may_take_net(tcp_chunks(), used, mine, users, who.1, who.2) {
            return Err(Status::NoMemory);
        }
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
                self.closing.push((
                    handle,
                    chunk,
                    now_us() + LINGER_MS * 1000,
                    (sock.client, sock.uid, sock.daemon),
                ));
            }
            Kind::Listen(_, ready) => {
                for (handle, chunk) in ready {
                    self.drop_tcp(handle, chunk);
                }
            }
            Kind::Udp(handle) => drop(self.sockets.remove(handle)),
        }
    }

    fn defer(&mut self, _ctx: &mut Ctx, badge: u64, wait: Wait, timeout_us: Option<u64>) -> Reply {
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
        self.pending.push(Pending {
            badge,
            wait,
            deadline: timeout_us.map(|t| now_us() + t),
            key: self.asking,
            result: None,
        });
        Reply::Now(Response::err(Status::Pending))
    }

    /// The client's call that waited, if `key` is the same request asked again: its result,
    /// or `Pending` still. Another request gives it up.
    fn answer(&mut self, client: u64, key: [u64; 4]) -> Option<Response> {
        let i = self
            .pending
            .iter()
            .position(|p| client_of(p.badge) == client)?;
        if self.pending[i].key == key {
            let r = self.pending[i].result;
            if r.is_some() {
                self.pending.remove(i);
            }
            return Some(r.unwrap_or(Response::err(Status::Pending)));
        }
        let p = self.pending.remove(i);
        if p.result.is_none() {
            self.finish(&p, &Response::err(Status::Closed));
        }
        None
    }

    /// One of the interface's addresses as `ip addr` shows it.
    fn if_addr(&self, cidr: &IpCidr) -> abi::IfAddr {
        use abi::ifaddr::{DHCP, LINK_LOCAL, SLAAC, STATIC};
        let mut a = abi::IfAddr {
            prefix: cidr.prefix_len(),
            ..abi::IfAddr::default()
        };
        match cidr.address() {
            IpAddress::Ipv4(v4) => {
                a.family = 4;
                a.addr[..4].copy_from_slice(&v4.octets());
                a.flags = if LOOPBACK.contains_addr(&v4) {
                    abi::ifaddr::LOOPBACK
                } else if (self.info.config == 1 && v4.to_bits() == self.info.ip)
                    || self
                        .links
                        .iter()
                        .any(|l| l.addr.is_some_and(|c| c.address() == v4))
                {
                    DHCP
                } else {
                    STATIC
                };
            }
            IpAddress::Ipv6(v6) => {
                a.family = 6;
                a.addr = v6.octets();
                a.flags = if v6.is_loopback() {
                    abi::ifaddr::LOOPBACK
                } else if v6.is_unicast_link_local() {
                    LINK_LOCAL
                } else {
                    SLAAC
                };
            }
        }
        a
    }

    /// The routes: the networks of our addresses (connected), then the table's (gateways).
    fn routes(&mut self) -> Vec<abi::RouteInfo> {
        let mut out = Vec::new();
        let Some(iface) = self.iface.as_mut() else {
            return out;
        };
        let raw = |a: IpAddress| match a {
            IpAddress::Ipv4(v) => {
                let mut b = [0u8; 16];
                b[..4].copy_from_slice(&v.octets());
                (4, b)
            }
            IpAddress::Ipv6(v) => (6, v.octets()),
        };
        for cidr in iface.ip_addrs() {
            if is_loopback(cidr.address()) {
                continue;
            }
            let (family, src) = raw(cidr.address());
            let dest = match cidr {
                IpCidr::Ipv4(c) => raw(IpAddress::Ipv4(c.network().address())).1,
                IpCidr::Ipv6(c) => {
                    // The network: the address with the bits past the prefix cleared.
                    let mask = u128::MAX
                        .checked_shl(128 - c.prefix_len() as u32)
                        .unwrap_or(0);
                    raw(IpAddress::Ipv6(Ipv6Addr::from(
                        c.address().to_bits() & mask,
                    )))
                    .1
                }
            };
            out.push(abi::RouteInfo {
                family,
                prefix: cidr.prefix_len(),
                flags: 2,
                dest,
                src,
                ..abi::RouteInfo::default()
            });
        }
        iface.routes_mut().update(|routes| {
            for r in routes.iter() {
                let (family, dest) = raw(r.cidr.address());
                out.push(abi::RouteInfo {
                    family,
                    prefix: r.cidr.prefix_len(),
                    flags: 1,
                    dest,
                    gateway: raw(r.via_router).1,
                    ..abi::RouteInfo::default()
                });
            }
        });
        out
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

    /// whether the rules let this caller send to `to` (`port`: theirs). Loopback and
    /// our own addresses are never filtered.
    fn allowed_out(&self, badge: u64, proto: firewall::Proto, to: IpAddress, port: u16) -> bool {
        let ip: core::net::IpAddr = to.into();
        if ip.is_loopback() || self.iface.as_ref().is_some_and(|i| i.has_ip_addr(to)) {
            return true;
        }
        let uid = ipc::badge_uid(badge) as u32;
        self.nic
            .as_ref()
            .is_none_or(|n| n.fw.borrow_mut().out(proto, ip, port, uid))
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
                // the addresses the rules let this caller reach.
                let remotes: Vec<IpEndpoint> = remotes
                    .into_iter()
                    .filter(|r| self.allowed_out(badge, firewall::Proto::Tcp, r.addr, r.port))
                    .collect();
                if remotes.is_empty() {
                    return Err(Status::NotPermitted);
                }
                let (handle, chunk) = self.new_tcp(who(badge))?;
                let h = match self.add_sock(Sock::new(who(badge), Kind::Tcp(handle, chunk))) {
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
                    let Ok((handle, chunk)) = self.new_tcp(who(badge)) else {
                        break;
                    };
                    let _ = self.sockets.get_mut::<tcp::Socket>(handle).listen(port);
                    ready.push((handle, chunk));
                }
                if ready.is_empty() {
                    return Err(Status::NoMemory);
                }
                let h = self.add_sock(Sock::new(who(badge), Kind::Listen(port, ready)))?;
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
                let h = self.add_sock(Sock::new(who(badge), Kind::Udp(handle)));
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
                if !self.allowed_out(badge, firewall::Proto::Udp, to.addr, to.port) {
                    return Err(Status::NotPermitted);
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
                let job = resolver::Job::new(
                    name,
                    &self.search(),
                    self.ipv6_routable(),
                    self.ipv6_global(),
                );
                let wait = Wait::Resolve { job };
                Ok(self.defer(ctx, badge, wait, Some(CONNECT_MS * 1000)))
            }
            abi::net::PING => {
                let size = ((req.len >> 16) & 0xffff) as usize;
                let addr = read_addr(shm)?.addr;
                if !self.allowed_out(badge, firewall::Proto::Icmp, addr, 0) {
                    return Err(Status::NotPermitted);
                }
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
            abi::net::IFACES => {
                let Some(iface) = self.iface.as_ref() else {
                    return Err(Status::NotFound);
                };
                let Some(nic) = self.nic.as_ref() else {
                    return Err(Status::NotFound);
                };
                // eth1...'s own addresses are theirs; every other one is eth0's.
                let extra = self.extra4();
                for (k, link) in nic.links.iter().enumerate() {
                    let mut info = abi::IfInfo {
                        mac: link.mac,
                        link: nic.link_up(k) as u8,
                        mtu: nic.mtu() as u16,
                        rx_packets: link.rx.get(),
                        tx_packets: link.tx.get(),
                        ..abi::IfInfo::default()
                    };
                    let name = alloc::format!("eth{k}");
                    info.name[..name.len()].copy_from_slice(name.as_bytes());
                    let mine = |c: &&IpCidr| match (k, c) {
                        (0, IpCidr::Ipv4(c)) => !extra.contains(c),
                        (0, _) => true,
                        (k, IpCidr::Ipv4(c)) => self.links[k - 1].addr == Some(*c),
                        _ => false,
                    };
                    for (slot, cidr) in info
                        .addrs
                        .iter_mut()
                        .zip(iface.ip_addrs().iter().filter(mine))
                    {
                        *slot = self.if_addr(cidr);
                        info.naddr += 1;
                    }
                    put_struct(shm, k * core::mem::size_of::<abi::IfInfo>(), &info);
                }
                now(Reply::Now(Response::ok(nic.links.len() as u64)))
            }
            abi::net::ROUTES => {
                let routes = self.routes();
                let size = core::mem::size_of::<abi::RouteInfo>();
                let n = routes.len().min(shm.len() / size);
                for (i, r) in routes.iter().take(n).enumerate() {
                    put_struct(shm, i * size, r);
                }
                now(Reply::Now(Response::ok(n as u64)))
            }
            abi::net::NEIGH => {
                let at = now_us();
                let size = core::mem::size_of::<abi::NeighInfo>();
                let mut n = 0;
                if let Some(nic) = &self.nic {
                    for &(addr, v6, mac, seen) in
                        nic.neighbours.borrow().iter().take(shm.len() / size)
                    {
                        let info = abi::NeighInfo {
                            family: if v6 { 6 } else { 4 },
                            iface: 0,
                            mac,
                            addr,
                            age: ((at - seen) / 1_000_000) as u32,
                        };
                        put_struct(shm, n * size, &info);
                        n += 1;
                    }
                }
                now(Reply::Now(Response::ok(n as u64)))
            }
            abi::net::ADDR_ADD | abi::net::ADDR_DEL | abi::net::ROUTE_ADD | abi::net::ROUTE_DEL
                if !root =>
            {
                Err(Status::NotPermitted)
            }
            abi::net::ADDR_ADD | abi::net::ADDR_DEL => {
                let a = read_addr(shm)?;
                let cidr = match a.addr {
                    IpAddress::Ipv4(v4) if a.port <= 32 => {
                        IpCidr::Ipv4(Ipv4Cidr::new(v4, a.port as u8))
                    }
                    IpAddress::Ipv6(v6) if a.port <= 128 => {
                        IpCidr::Ipv6(Ipv6Cidr::new(v6, a.port as u8))
                    }
                    _ => return Err(Status::BadRequest),
                };
                let iface = self.iface.as_mut().ok_or(Status::NotFound)?;
                let mut result = Ok(());
                iface.update_ip_addrs(|addrs| {
                    let at = addrs.iter().position(|c| *c == cidr);
                    result = match (req.handle == abi::net::ADDR_ADD, at) {
                        (true, Some(_)) => Err(Status::Exists),
                        (true, None) => addrs.push(cidr).map_err(|_| Status::NoMemory),
                        (false, Some(i)) => {
                            addrs.remove(i);
                            Ok(())
                        }
                        (false, None) => Err(Status::NotFound),
                    };
                });
                result?;
                if let (IpCidr::Ipv4(c), true) = (cidr, req.handle == abi::net::ADDR_ADD)
                    && self.info.ip == 0
                {
                    // The first IPv4 address: what `ifconfig` shows, and the default source.
                    self.info.ip = c.address().to_bits();
                    self.info.prefix = c.prefix_len();
                    self.info.config = 2;
                }
                now(Reply::Now(Response::ok(0)))
            }
            abi::net::ROUTE_ADD | abi::net::ROUTE_DEL => {
                let dest = read_addr(shm)?;
                let via = read_addr_at(shm, core::mem::size_of::<abi::SockAddr>())?.addr;
                let cidr = match dest.addr {
                    IpAddress::Ipv4(v4) if dest.port <= 32 => {
                        IpCidr::Ipv4(Ipv4Cidr::new(v4, dest.port as u8))
                    }
                    IpAddress::Ipv6(v6) if dest.port <= 128 => {
                        IpCidr::Ipv6(Ipv6Cidr::new(v6, dest.port as u8))
                    }
                    _ => return Err(Status::BadRequest),
                };
                let iface = self.iface.as_mut().ok_or(Status::NotFound)?;
                let add = req.handle == abi::net::ROUTE_ADD;
                let mut result = Ok(());
                iface.routes_mut().update(|routes| {
                    let at = routes.iter().position(|r| r.cidr == cidr);
                    result = match (add, at) {
                        (true, Some(_)) => Err(Status::Exists),
                        (true, None) => routes
                            .push(smoltcp::iface::Route {
                                cidr,
                                via_router: via,
                                preferred_until: None,
                                expires_at: None,
                            })
                            .map_err(|_| Status::NoMemory),
                        (false, Some(i)) => {
                            routes.remove(i);
                            Ok(())
                        }
                        (false, None) => Err(Status::NotFound),
                    };
                });
                result?;
                if cidr.prefix_len() == 0 && matches!(via, IpAddress::Ipv4(_)) {
                    self.info.gateway = if add {
                        match via {
                            IpAddress::Ipv4(v) => v.to_bits(),
                            IpAddress::Ipv6(_) => 0,
                        }
                    } else {
                        0
                    };
                }
                now(Reply::Now(Response::ok(0)))
            }
            abi::net::HOSTNAME => {
                let n = self.hostname.len().min(shm.len());
                shm[..n].copy_from_slice(&self.hostname.as_bytes()[..n]);
                now(Reply::Now(Response::ok(n as u64)))
            }
            abi::net::SET_HOSTNAME => {
                if !root {
                    return Err(Status::NotPermitted);
                }
                let name =
                    core::str::from_utf8(shm.get(..req.len as usize).ok_or(Status::TooLarge)?)
                        .map_err(|_| Status::BadRequest)?;
                if !valid_hostname(name) {
                    return Err(Status::BadRequest);
                }
                self.hostname = name.into();
                now(Reply::Now(Response::ok(0)))
            }
            abi::net::DNS_SERVERS => {
                let size = core::mem::size_of::<abi::SockAddr>();
                let servers = self.dns_servers();
                for (i, a) in servers.iter().enumerate() {
                    write_addr(shm, i * size, IpEndpoint::new(*a, 53));
                }
                now(Reply::Now(Response::ok(servers.len() as u64)))
            }
            abi::net::TRACE => {
                let dst = read_addr(shm)?;
                let proto = if dst.port == 0 {
                    firewall::Proto::Icmp
                } else {
                    firewall::Proto::Udp
                };
                if !self.allowed_out(badge, proto, dst.addr, dst.port) {
                    return Err(Status::NotPermitted);
                }
                let ttl = req.len.clamp(1, 64) as u8;
                let probe = if dst.port == 0 {
                    self.trace_seq = self.trace_seq.wrapping_add(1) | 0x8000;
                    Probe::Echo(self.trace_seq)
                } else {
                    Probe::Udp(self.port())
                };
                let wait = Wait::Trace {
                    dst,
                    ttl,
                    probe,
                    udp: None,
                    sent: None,
                };
                Ok(self.defer(ctx, badge, wait, Some(3_000_000)))
            }
            abi::net::FW_LOAD | abi::net::FW_LIST if !root => Err(Status::NotPermitted),
            abi::net::FW_LOAD => {
                let nic = self.nic.as_ref().ok_or(Status::NotFound)?;
                let text =
                    core::str::from_utf8(shm.get(..req.len as usize).ok_or(Status::TooLarge)?)
                        .map_err(|_| Status::BadRequest)?;
                let config = firewall::parse(text).map_err(|e| {
                    eprintln!("net: fw: /etc/firewall: {e}");
                    Status::BadRequest
                })?;
                let n = config.rules.len();
                nic.fw.borrow_mut().config = config;
                eprintln!("net: fw: {n} rules loaded");
                now(Reply::Now(Response::ok(n as u64)))
            }
            abi::net::FW_LIST => {
                let nic = self.nic.as_ref().ok_or(Status::NotFound)?;
                let fw = nic.fw.borrow();
                let c = &fw.config;
                let word = |a: bool| if a { "allow" } else { "deny" };
                let mut text = alloc::format!(
                    "in = {}\nout = {}\nlog = {}\n",
                    word(c.allow_in),
                    word(c.allow_out),
                    if c.log { "on" } else { "off" }
                );
                for (i, r) in c.rules.iter().enumerate() {
                    text.push_str(&alloc::format!("{:3}  {r}  ({} hits)\n", i + 1, r.hits));
                }
                text.push_str(&alloc::format!("blocked: {}\n", fw.blocked));
                let n = text.len().min(shm.len());
                shm[..n].copy_from_slice(&text.as_bytes()[..n]);
                now(Reply::Now(Response::ok(n as u64)))
            }
            abi::net::FILTER_WAIT | abi::net::FILTER_DETACH | abi::net::FILTER_STATUS if !root => {
                Err(Status::NotPermitted)
            }
            abi::net::FILTER_WAIT => {
                let nic = self.nic.as_ref().ok_or(Status::NotFound)?;
                let client = client_of(badge);
                // Detached while it was busy with a batch: it learns it now.
                if nic.filter_gone.get() == Some(client) {
                    return Err(Status::Closed);
                }
                {
                    let mut f = nic.filter.borrow_mut();
                    match f.as_ref() {
                        None => {
                            *f = Some(filter::Filter::new(client, req.len >> 32, req.len & 1 != 0));
                            libos::eprintln!(
                                "net: fw plugin attached (pid {}, on failure: {})",
                                req.len >> 32,
                                if req.len & 1 != 0 { "drop" } else { "pass" }
                            );
                        }
                        Some(f) if f.client != client => return Err(Status::Exists),
                        Some(_) => {}
                    }
                }
                nic.filter_verdicts(shm, (req.offset >> 32) as u32, req.offset as u32 as usize);
                Ok(self.defer(ctx, badge, Wait::Filter, None))
            }
            abi::net::FILTER_DETACH => {
                let nic = self.nic.as_ref().ok_or(Status::NotFound)?;
                let Some(client) = nic.filter.borrow().as_ref().map(|f| f.client) else {
                    return Err(Status::NotFound);
                };
                nic.filter_detach("unloaded");
                nic.filter_gone.set(Some(client));
                // Its waiting call learns it (`progress`: `Closed`).
                now(Reply::Now(Response::ok(0)))
            }
            abi::net::FILTER_STATUS => {
                let nic = self.nic.as_ref().ok_or(Status::NotFound)?;
                let text = nic
                    .filter
                    .borrow()
                    .as_ref()
                    .map(filter::Filter::status)
                    .ok_or(Status::NotFound)?;
                let n = text.len().min(shm.len());
                shm[..n].copy_from_slice(&text.as_bytes()[..n]);
                now(Reply::Now(Response::ok(n as u64)))
            }
            abi::net::CAPTURE | abi::net::CAPTURE_READ if !root => Err(Status::NotPermitted),
            abi::net::CAPTURE => {
                let nic = self.nic.as_ref().ok_or(Status::NotFound)?;
                if req.len == 0 {
                    *nic.capture.borrow_mut() = None;
                    return now(Reply::Now(Response::ok(0)));
                }
                // SAFETY: CaptureFilter is plain repr(C) data; the region is larger.
                let filter = unsafe { shm.as_ptr().cast::<abi::CaptureFilter>().read_unaligned() };
                let wall = libos::Handle::from_slot(abi::CAP_DEVICES)
                    .control(abi::devices::WALL_CLOCK_US, 0)
                    .unwrap_or(0);
                *nic.capture.borrow_mut() = Some(nic::Capture {
                    filter,
                    base_us: wall.saturating_sub(now_us()),
                    ring: Default::default(),
                    dropped: 0,
                });
                now(Reply::Now(Response::ok(0)))
            }
            abi::net::CAPTURE_READ => {
                let ms = req.offset.clamp(1, 10_000);
                Ok(self.defer(ctx, badge, Wait::CaptureRead, Some(ms * 1000)))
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
                        self.new_tcp(who(badge)).ok().map(|(s, c)| {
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
                let owner = who(badge);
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
                if let Ok((s, c)) = self.new_tcp(owner) {
                    let _ = self.sockets.get_mut::<tcp::Socket>(s).listen(port);
                    if let Some(Sock {
                        kind: Kind::Listen(_, ready),
                        ..
                    }) = self.socks[*h].as_mut()
                    {
                        ready.push((s, c));
                    }
                }
                match self.add_sock(Sock::new(owner, Kind::Tcp(handle, chunk))) {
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
            Wait::Resolve { job } => match self.resolve_step(job)? {
                Ok(found) => {
                    let size = core::mem::size_of::<abi::SockAddr>();
                    let n = found.len().min(shm.len() / size);
                    for (i, a) in found.iter().take(n).enumerate() {
                        write_addr(shm, i * size, IpEndpoint::new(*a, 0));
                    }
                    Some(Response::ok(n as u64))
                }
                Err(e) => Some(Response::err(e)),
            },
            Wait::Trace {
                dst,
                ttl,
                probe,
                udp,
                sent,
            } => {
                if sent.is_none() {
                    let payload = [0x40u8; 32];
                    match *probe {
                        Probe::Udp(port) => {
                            let buffer = || {
                                udp::PacketBuffer::new(
                                    vec![udp::PacketMetadata::EMPTY; 2],
                                    vec![0; 256],
                                )
                            };
                            let mut socket = udp::Socket::new(buffer(), buffer());
                            if socket.bind(port).is_err() {
                                return Some(Response::err(Status::NoMemory));
                            }
                            socket.set_hop_limit(Some(*ttl));
                            let _ = socket.send_slice(&payload, *dst);
                            *udp = Some(self.sockets.add(socket));
                        }
                        Probe::Echo(seq) => {
                            let socket = self.sockets.get_mut::<icmp::Socket>(self.icmp);
                            socket.set_hop_limit(Some(*ttl));
                            let kind = if matches!(dst.addr, IpAddress::Ipv4(_)) {
                                8
                            } else {
                                128
                            };
                            if let Ok(buf) = socket.send(8 + payload.len(), dst.addr) {
                                buf[..8].copy_from_slice(&[kind, 0, 0, 0, 0, 0, 0, 0]);
                                buf[4..6].copy_from_slice(&self.ident.to_be_bytes());
                                buf[6..8].copy_from_slice(&seq.to_be_bytes());
                                buf[8..].copy_from_slice(&payload);
                            }
                        }
                    }
                    *sent = Some(now_us());
                    return None;
                }
                let i = self.traces.iter().position(|t| t.0 == *probe)?;
                let (_, kind, from, at) = self.traces.remove(i);
                write_addr(shm, 0, IpEndpoint::new(from, 0));
                Some(Response::ok(kind << 48 | (at - sent.unwrap())))
            }
            Wait::Filter => {
                let nic = self.nic.as_ref()?;
                // Detached (`fw plugin unload`), or another plugin took its place: it ends.
                if nic.filter.borrow().as_ref().map(|f| f.client) != Some(client_of(badge)) {
                    return Some(Response::err(Status::Closed));
                }
                nic.filter_batch(shm).map(|n| Response::ok(n as u64))
            }
            Wait::CaptureRead => {
                let nic = self.nic.as_ref()?;
                let mut c = nic.capture.borrow_mut();
                let c = c.as_mut()?;
                let n = c.take(shm);
                (n > 0).then(|| Response::ok(n as u64))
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
    fn echo_replies(&mut self) {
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
            if let Some(p) = self.pending.iter_mut().find(|p| {
                p.result.is_none()
                    && matches!(p.wait, Wait::Ping { seq, sent: Some(_), .. } if seq == seq_no)
            }) {
                let Wait::Ping { sent: Some(t), .. } = p.wait else {
                    unreachable!()
                };
                p.result = Some(Response::ok(at - t));
                server::ready(client_of(p.badge));
            }
        }
    }

    /// mDNS responder: questions for `<hostname>.local` (A, AAAA, ANY) get this
    /// machine's addresses. A question from port 5353 is answered to the group; from another
    /// port ("legacy unicast", RFC 6762 6.7) to the asker, with its id.
    fn mdns_answer(&mut self) {
        let mut packet = [0u8; 1500];
        while let Ok((n, meta)) = self
            .sockets
            .get_mut::<udp::Socket>(self.mdns)
            .recv_slice(&mut packet)
        {
            let Ok(msg) = dns::parse(&packet[..n]) else {
                continue;
            };
            if msg.response {
                continue;
            }
            let ours = alloc::format!("{}.local", self.hostname);
            let mut records = Vec::new();
            for q in msg
                .questions
                .iter()
                .filter(|q| q.name.eq_ignore_ascii_case(&ours))
            {
                for (qtype, want) in [
                    (dns::A, q.qtype != dns::AAAA),
                    (dns::AAAA, q.qtype != dns::A),
                ] {
                    if !want || !matches!(q.qtype, dns::A | dns::AAAA | dns::ANY) {
                        continue;
                    }
                    let iface = self.iface.as_ref().unwrap();
                    for a in iface
                        .ip_addrs()
                        .iter()
                        .map(|c| c.address())
                        .filter(|a| !is_loopback(*a))
                    {
                        let data = match (a, qtype) {
                            (IpAddress::Ipv4(v4), dns::A) => dns::Data::A(v4.octets()),
                            (IpAddress::Ipv6(v6), dns::AAAA) => dns::Data::Aaaa(v6.octets()),
                            _ => continue,
                        };
                        records.push(dns::Record {
                            name: ours.clone(),
                            rtype: qtype,
                            class: dns::CLASS_IN | dns::MDNS_BIT,
                            ttl: 120,
                            data,
                        });
                    }
                }
            }
            if records.is_empty() {
                continue;
            }
            let legacy = meta.endpoint.port != resolver::MDNS_PORT;
            let (id, to) = if legacy {
                (msg.id, meta.endpoint)
            } else {
                let group = if matches!(meta.endpoint.addr, IpAddress::Ipv6(_)) {
                    MDNS_V6
                } else {
                    MDNS_V4
                };
                (0, IpEndpoint::new(group, resolver::MDNS_PORT))
            };
            if let Ok(answer) = dns::answer(id, &records) {
                let _ = self
                    .sockets
                    .get_mut::<udp::Socket>(self.mdns)
                    .send_slice(&answer, to);
            }
        }
    }

    /// The cable was plugged or pulled: back up, DHCP starts again (a new network
    /// may be there); down, the addresses stay (as Linux keeps them) but `ifconfig` says so.
    fn link_changed(&mut self) {
        let Some(up) = self.nic.as_ref().map(|n| n.link_up(0)) else {
            return;
        };
        let was = self.info.link == 1;
        self.info.link = up as u8;
        if up == was {
            return;
        }
        println!("net: eth0 link {}", if up { "up" } else { "down" });
        if up && let Some(dhcp) = self.dhcp {
            self.sockets.get_mut::<dhcpv4::Socket>(dhcp).reset();
        }
    }

    /// ICMP and ICMPv6 copies (raw sockets): "port unreachable" for a UDP socket's last peer,
    /// and the DNS server in a router's advertisement (RDNSS, RFC 8106).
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
            if p.len() >= 20 {
                let from = IpAddress::Ipv4(Ipv4Addr::new(p[12], p[13], p[14], p[15]));
                self.trace_answer(p.get(ihl..).unwrap_or(&[]), from, false);
            }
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
            let from = IpAddress::Ipv6(Ipv6Addr::from(<[u8; 16]>::try_from(&p[8..24]).unwrap()));
            self.trace_answer(icmp, from, true);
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

    /// An ICMP message (`v6`: ICMPv6) from `from` that answers a `traceroute` probe: time
    /// exceeded (a hop), unreachable (port unreachable: the destination), or an echo reply.
    fn trace_answer(&mut self, icmp: &[u8], from: IpAddress, v6: bool) {
        use abi::net::trace::*;
        if icmp.len() < 8 {
            return;
        }
        let (exceeded, unreachable, echo_reply, port_code) =
            if v6 { (3, 1, 129, 4) } else { (11, 3, 0, 3) };
        let echo = |b: &[u8]| -> Option<Probe> {
            let ident = u16::from_be_bytes([*b.get(4)?, *b.get(5)?]);
            let seq = u16::from_be_bytes([*b.get(6)?, *b.get(7)?]);
            (ident == self.ident && seq & 0x8000 != 0).then_some(Probe::Echo(seq))
        };
        let (probe, kind) = if icmp[0] == echo_reply {
            (echo(icmp), REACHED)
        } else if icmp[0] == exceeded || icmp[0] == unreachable {
            // The packet it quotes: its IP header, then our UDP header or echo request.
            let inner = &icmp[8..];
            let (proto, at) = if v6 {
                (inner.get(6).copied(), 40)
            } else {
                (
                    inner.get(9).copied(),
                    (inner.first().copied().unwrap_or(0) & 15) as usize * 4,
                )
            };
            let quoted = inner.get(at..).unwrap_or(&[]);
            let probe = match proto {
                Some(17) if quoted.len() >= 2 => {
                    Some(Probe::Udp(u16::from_be_bytes([quoted[0], quoted[1]])))
                }
                Some(1 | 58) => echo(quoted),
                _ => None,
            };
            let kind = if icmp[0] == exceeded {
                HOP
            } else if icmp[1] == port_code {
                REACHED
            } else {
                UNREACHABLE
            };
            (probe, kind)
        } else {
            (None, 0)
        };
        if let Some(probe) = probe {
            if self.traces.len() >= 32 {
                self.traces.remove(0);
            }
            self.traces.push((probe, kind, from, now_us()));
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
    /// DNS servers changed: what was learnt from the old ones may be stale.
    fn update_dns(&mut self) {
        self.cache.clear();
    }

    /// DNS servers in the order asked: `/etc/resolver`'s, DHCP's (or static), the routers'
    /// IPv6 one; at most 3.
    fn dns_servers(&self) -> Vec<IpAddress> {
        let mut out: Vec<IpAddress> = self.resolver.servers.clone();
        if self.info.dns != 0 {
            out.push(ip(self.info.dns));
        }
        if self.info.dns6 != [0; 16] {
            out.push(IpAddress::Ipv6(Ipv6Addr::from(self.info.dns6)));
        }
        out.dedup();
        out.truncate(3);
        out
    }

    fn search(&self) -> Vec<String> {
        self.resolver
            .search
            .iter()
            .chain(self.dhcp_domain.iter())
            .cloned()
            .collect()
    }

    /// This machine's own name (`hostname`, `<hostname>.local`): its addresses.
    fn own_name(&self, name: &str, qtype: u16) -> Option<Vec<IpAddress>> {
        let name = name.to_ascii_lowercase();
        let host = self.hostname.to_ascii_lowercase();
        if name != host && name != alloc::format!("{host}.local") {
            return None;
        }
        let iface = self.iface.as_ref()?;
        Some(
            iface
                .ip_addrs()
                .iter()
                .map(|c| c.address())
                .filter(|a| !is_loopback(*a))
                .filter(|a| match a {
                    IpAddress::Ipv4(_) => qtype == dns::A,
                    IpAddress::Ipv6(v6) => qtype == dns::AAAA && !v6.is_unicast_link_local(),
                })
                .collect(),
        )
    }

    /// Moves a resolution forward: `Some` when it is over (its UDP socket then closed).
    fn resolve_step(&mut self, job: &mut resolver::Job) -> Option<Result<Vec<IpAddress>, Status>> {
        let at = now_us();
        let done = 'outer: loop {
            let Some((name, qtype)) = job.current().map(|(n, t)| (String::from(n), t)) else {
                break if job.found.is_empty() {
                    Err(Status::NotFound)
                } else {
                    Ok(core::mem::take(&mut job.found))
                };
            };
            if let Some(own) = self.own_name(&name, qtype) {
                job.found.extend(own);
                job.advance(false);
                continue;
            }
            if let Some(addrs) = self.cache.get(&name, qtype, at) {
                job.found.extend(addrs);
                job.advance(false);
                continue;
            }
            let servers = if job.mdns {
                alloc::vec![IpAddress::Ipv4(Ipv4Addr::new(224, 0, 0, 251))]
            } else {
                self.dns_servers()
            };
            if servers.is_empty() {
                return None; // no server yet (DHCP): the call's timeout ends it
            }
            let udp = match job.udp {
                Some(u) => u,
                None => {
                    let buffer = || {
                        udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0; 2048])
                    };
                    let mut socket = udp::Socket::new(buffer(), buffer());
                    if socket.bind(self.port()).is_err() {
                        break Err(Status::NoMemory);
                    }
                    let h = self.sockets.add(socket);
                    job.udp = Some(h);
                    h
                }
            };
            let server = servers[job.server % servers.len()];
            let port = if job.mdns { resolver::MDNS_PORT } else { 53 };
            if job.deadline == 0 {
                let mut id = [0u8; 2];
                let _ = libos::random(&mut id);
                job.id = u16::from_le_bytes(id);
                // mDNS from an ordinary port is a "legacy unicast" query: answered to us.
                let Ok(q) = dns::query(job.id, &name, qtype, dns::CLASS_IN, !job.mdns) else {
                    break Err(Status::BadRequest);
                };
                let _ = self
                    .sockets
                    .get_mut::<udp::Socket>(udp)
                    .send_slice(&q, IpEndpoint::new(server, port));
                job.deadline = at + self.resolver.timeout_us;
                return None;
            }
            let mut packet = [0u8; 2048];
            while let Ok((n, meta)) = self
                .sockets
                .get_mut::<udp::Socket>(udp)
                .recv_slice(&mut packet)
            {
                let Ok(msg) = dns::parse(&packet[..n]) else {
                    continue;
                };
                if msg.id != job.id || !msg.response || (!job.mdns && meta.endpoint.addr != server)
                {
                    continue;
                }
                if msg.rcode == dns::NXDOMAIN {
                    for t in [dns::A, dns::AAAA] {
                        self.cache
                            .put(&name, t, Vec::new(), resolver::negative_us(), at);
                    }
                    job.advance(true);
                    continue 'outer;
                }
                let (data, ttl) = dns::addresses(&msg, &name);
                let addrs: Vec<IpAddress> = data
                    .iter()
                    .filter_map(|d| match (d, qtype) {
                        (dns::Data::A(a), dns::A) => {
                            Some(IpAddress::Ipv4(Ipv4Addr::new(a[0], a[1], a[2], a[3])))
                        }
                        (dns::Data::Aaaa(a), dns::AAAA) => {
                            Some(IpAddress::Ipv6(Ipv6Addr::from(*a)))
                        }
                        _ => None,
                    })
                    .collect();
                let keep = if addrs.is_empty() {
                    // Evidence for `fetch: example.com: not found` (2 test runs in 39).
                    println!(
                        "net: dns: {name} type {qtype}: no address from {server} (rcode {}, {} records)",
                        msg.rcode,
                        data.len()
                    );
                    resolver::negative_us()
                } else {
                    resolver::keep_us(ttl)
                };
                self.cache.put(&name, qtype, addrs.clone(), keep, at);
                job.found.extend(addrs);
                job.advance(false);
                continue 'outer;
            }
            if at >= job.deadline {
                println!("net: dns: {name} type {qtype}: no answer from {server} in time");
                if !job.next_server(servers.len()) {
                    job.advance(false);
                }
                continue;
            }
            return None;
        };
        if let Some(udp) = job.udp.take() {
            drop(self.sockets.remove(udp));
        }
        Some(done)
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
                // the interface MTU (26), NTP servers (42), the domain (15).
                let (mut mtu, mut ntp, mut domain) = (None, Vec::new(), None);
                if let Some(packet) = &c.packet {
                    for o in packet.options() {
                        match (o.kind, o.data) {
                            (26, &[a, b]) => mtu = Some(u16::from_be_bytes([a, b])),
                            (42, d) => ntp.extend(
                                d.as_chunks::<4>()
                                    .0
                                    .iter()
                                    .map(|q| alloc::format!("{}.{}.{}.{}", q[0], q[1], q[2], q[3])),
                            ),
                            (15, d) => {
                                domain = core::str::from_utf8(d)
                                    .ok()
                                    .map(|d| String::from(d.trim_end_matches('\0')))
                                    .filter(|d| !d.is_empty())
                            }
                            _ => {}
                        }
                    }
                }
                Some(Some((c.address, c.router, dns, mtu, ntp, domain)))
            }
            Some(dhcpv4::Event::Deconfigured) => Some(None),
            None => None,
        };
        let extra = self.extra4();
        let iface = self.iface.as_mut().unwrap();
        match event {
            Some(Some((cidr, gw, dns, mtu, ntp_servers, domain))) => {
                apply(iface, cidr, gw, &extra);
                self.info.config = 1;
                self.set_addresses(cidr, gw, dns);
                if let (Some(mtu), Some(nic)) = (mtu, &self.nic) {
                    nic.set_mtu(mtu as usize);
                }
                if let Some(n) = self.ntp.as_mut() {
                    n.dhcp = ntp_servers;
                }
                self.dhcp_domain = domain;
                println!(
                    "net: {cidr} via DHCP, gateway {}, DNS {}",
                    gw.unwrap_or(Ipv4Addr::UNSPECIFIED),
                    dns.unwrap_or(Ipv4Addr::UNSPECIFIED)
                );
            }
            Some(None) => {
                iface.update_ip_addrs(|a| {
                    a.retain(|a| matches!(a, IpCidr::Ipv6(_)));
                    for &c in &extra {
                        let _ = a.push(IpCidr::Ipv4(c));
                    }
                    let _ = a.push(IpCidr::Ipv4(LOOPBACK));
                });
                if let Some(nic) = &self.nic {
                    nic.links[0].ip.set(0);
                }
                iface.routes_mut().remove_default_ipv4_route();
                (self.info.ip, self.info.config) = (0, 0);
            }
            None => {}
        }
    }

    /// eth1...'s addresses, kept when eth0's change.
    fn extra4(&self) -> Vec<Ipv4Cidr> {
        self.links.iter().filter_map(|l| l.addr).collect()
    }

    /// DHCP of eth1...: each card's address comes and goes; eth0's (first: smoltcp's source
    /// for other networks), theirs, then 127.0.0.1/8.
    fn link_dhcp_events(&mut self) {
        let Some(nic) = self.nic.as_ref() else { return };
        for i in 0..self.links.len() {
            let l = &mut self.links[i];
            let mut dev = nic::LinkDevice { nic, k: i + 1 };
            l.iface.poll(instant(), &mut dev, &mut l.sockets);
            let cidr = match l.sockets.get_mut::<dhcpv4::Socket>(l.dhcp).poll() {
                Some(dhcpv4::Event::Configured(c)) => Some(c.address),
                Some(dhcpv4::Event::Deconfigured) if l.addr.is_some() => None,
                _ => continue,
            };
            l.addr = cidr;
            nic.links[i + 1]
                .ip
                .set(cidr.map_or(0, |c| c.address().to_bits()));
            let eth0 = (self.info.ip != 0)
                .then(|| Ipv4Cidr::new(Ipv4Addr::from_bits(self.info.ip), self.info.prefix));
            let extra = self.extra4();
            if let Some(iface) = self.iface.as_mut() {
                iface.update_ip_addrs(|a| {
                    a.retain(|a| matches!(a, IpCidr::Ipv6(_)));
                    for c in eth0.iter().chain(&extra) {
                        let _ = a.push(IpCidr::Ipv4(*c));
                    }
                    let _ = a.push(IpCidr::Ipv4(LOOPBACK));
                });
            }
            match cidr {
                Some(c) => println!("net: eth{} {c} via DHCP", i + 1),
                None => println!("net: eth{} lost its address", i + 1),
            }
        }
    }

    fn set_addresses(&mut self, cidr: Ipv4Cidr, gw: Option<Ipv4Addr>, dns: Option<Ipv4Addr>) {
        self.info.ip = cidr.address().to_bits();
        if let Some(nic) = &self.nic {
            nic.links[0].ip.set(self.info.ip);
        }
        self.info.prefix = cidr.prefix_len();
        self.info.gateway = gw.map_or(0, Ipv4Addr::to_bits);
        self.info.dns = dns.map_or(0, Ipv4Addr::to_bits);
        self.update_dns();
    }

    /// The clock: at boot and then every hour, resolve a server, send, wait
    /// for the answer; each attempt ends at its deadline and the next one waits twice as long.
    /// Up to 0.5 s off the clock is slewed, beyond it is set.
    fn sntp(&mut self) {
        if !self.configured() {
            return;
        }
        let Some(mut n) = self.ntp.take() else { return };
        let at = now_us();
        if at < n.next_sync {
            self.ntp = Some(n);
            return;
        }
        let list = n.list();
        if n.deadline == 0 {
            n.tries = 0;
            n.server = list[0].clone();
            n.addr = n.server.parse().ok();
            n.deadline = at + ntp::FIRST_WAIT_US;
        }
        if at >= n.deadline {
            if let Some(udp) = n.udp.take() {
                drop(self.sockets.remove(udp));
            }
            if let Some(udp) = n.job.take().and_then(|j| j.udp) {
                drop(self.sockets.remove(udp));
            }
            n.tries += 1;
            if n.tries >= ntp::TRIES {
                if !n.synced {
                    eprintln!(
                        "net: no answer from the time servers ({}); keeping the RTC's time",
                        list.join(" ")
                    );
                }
                n.next_sync = at + ntp::RESYNC_US;
                n.deadline = 0;
                self.ntp = Some(n);
                return;
            }
            n.server = list[n.tries as usize % list.len()].clone();
            n.addr = n.server.parse().ok();
            n.deadline = at + (ntp::FIRST_WAIT_US << n.tries);
        }
        if n.addr.is_none() {
            let mut job = n
                .job
                .take()
                .unwrap_or_else(|| resolver::Job::new(&n.server, &[], false, false));
            match self.resolve_step(&mut job) {
                None => n.job = Some(job),
                Some(Ok(addrs)) => {
                    n.addr = addrs.iter().find_map(|a| match a {
                        IpAddress::Ipv4(a) => Some(*a),
                        IpAddress::Ipv6(_) => None,
                    })
                }
                Some(Err(_)) => {} // the next attempt asks again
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
            let devices = libos::Handle::from_slot(abi::CAP_DEVICES);
            let local = devices.control(abi::devices::WALL_CLOCK_US, 0).unwrap_or(0);
            let off = wall as i64 - local as i64;
            let set = if n.synced && off.unsigned_abs() <= ntp::SLEW_MAX_US {
                devices.call(Op::Control, abi::devices::ADJUST_WALL_CLOCK, off as u64, 0)
            } else {
                devices.call(
                    Op::Control,
                    abi::devices::SET_WALL_CLOCK,
                    wall,
                    abi::devices::clock::NTP,
                )
            };
            match set {
                Ok(_) if !n.synced => println!(
                    "net: time from {} ({addr}); the RTC was {} s off",
                    n.server,
                    off / 1_000_000
                ),
                Ok(_) => {}
                Err(e) => eprintln!("net: cannot set the clock: {e:?}"),
            }
            n.synced = true;
            n.next_sync = at + ntp::RESYNC_US;
            n.deadline = 0;
            drop(self.sockets.remove(udp));
            n.udp = None;
            self.ntp = Some(n);
            return;
        }
        self.ntp = Some(n);
    }

    /// Clients that ended: their sockets close and their waiting calls are forgotten.
    fn forget_ended(&mut self) {
        let mut ended = [0u64; 4];
        for (e, w) in ended.iter_mut().zip(&net_page().ended) {
            *e = w.swap(0, Ordering::AcqRel);
        }
        let gone = |client: u64| ended[(client / 64) as usize % 4] & (1 << (client % 64)) != 0;
        // a packet-filter plugin that ended (a trap, the CPU limit, `kill`).
        if let Some(nic) = self.nic.as_ref() {
            if nic.filter.borrow().as_ref().is_some_and(|f| gone(f.client)) {
                nic.filter_detach("its process ended");
            }
            if nic.filter_gone.get().is_some_and(gone) {
                nic.filter_gone.set(None);
            }
        }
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
        for p in dead.iter().filter(|p| p.result.is_none()) {
            self.finish(p, &Response::err(Status::Closed));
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
    fn pump_once(&mut self, _ctx: &mut Ctx) -> bool {
        if self.iface.is_none() || self.nic.is_none() {
            return false;
        }
        self.reap_closing(now_us());
        let (Some(iface), Some(nic)) = (self.iface.as_mut(), self.nic.as_mut()) else {
            return false;
        };
        iface.poll(instant(), nic, &mut self.sockets);
        self.dhcp_events();
        self.link_dhcp_events();
        self.icmp_copies();
        self.note_ipv6();
        self.mdns_answer();
        self.sntp();
        self.echo_replies();
        let at = now_us();
        if let Some(nic) = self.nic.as_ref() {
            nic.filter_timeout(at);
        }
        let mut pending = core::mem::take(&mut self.pending);
        pending.retain_mut(|p| {
            if p.result.is_some() {
                return true; // done, until the client asks again
            }
            let done = self.progress(p.badge, &mut p.wait).or_else(|| {
                p.deadline.is_some_and(|d| d <= at).then(|| match p.wait {
                    Wait::CaptureRead => Response::ok(0), // nothing in that time
                    _ => Response::err(Status::TimedOut),
                })
            });
            match done {
                Some(r) => {
                    self.finish(p, &r);
                    p.result = Some(r);
                    server::ready(client_of(p.badge));
                    true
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
        self.reap_closing(at);
        changed
    }

    /// Frees the buffers of closing sockets that are done (see the rule inside), then tops up
    /// the listeners with them. Runs before the stack too: a SYN arriving after a
    /// burst then finds a listening socket instead of a reset.
    fn reap_closing(&mut self, at: u64) {
        let mut closing = core::mem::take(&mut self.closing);
        closing.retain(|&(handle, chunk, until, _)| {
            let socket = self.sockets.get::<tcp::Socket>(handle);
            let st = socket.state();
            // Both FINs exchanged: the peer has nothing more to say, only ACKs are missing. They
            // get FIN_LINGER_MS, not the whole linger: VirtualBox's NAT never ACKs after its host
            // side closed (15 of a headless machine's 20 buffers waited 10 s in CLOSING
            // after a burst of connections, and new ones were refused meanwhile).
            let finished = matches!(st, tcp::State::Closing | tcp::State::LastAck)
                && (socket.send_queue() == 0 || at + (LINGER_MS - FIN_LINGER_MS) * 1000 >= until);
            let done =
                matches!(st, tcp::State::Closed | tcp::State::TimeWait) || finished || until <= at;
            if done {
                self.drop_tcp(handle, chunk);
            }
            !done
        });
        self.closing = closing;
        self.refill_listeners();
    }

    /// No free TCP buffer for a listener: how many sockets are in each state (closing ones
    /// apart), at most every 10 s.
    fn note_no_buffers(&mut self) {
        let at = now_us();
        if at < self.no_buffers_noted + 10_000_000 {
            return;
        }
        self.no_buffers_noted = at;
        let mut counts: alloc::collections::BTreeMap<alloc::string::String, usize> =
            alloc::collections::BTreeMap::new();
        for sock in self.socks.iter().flatten() {
            let handles: Vec<SocketHandle> = match &sock.kind {
                Kind::Tcp(h, _) => alloc::vec![*h],
                Kind::Listen(_, ready) => ready.iter().map(|&(h, _)| h).collect(),
                Kind::Udp(_) => Vec::new(),
            };
            for h in handles {
                let st = alloc::format!("{}", self.sockets.get::<tcp::Socket>(h).state());
                *counts.entry(st).or_default() += 1;
            }
        }
        for &(h, ..) in &self.closing {
            let st = alloc::format!("closing {}", self.sockets.get::<tcp::Socket>(h).state());
            *counts.entry(st).or_default() += 1;
        }
        let parts: Vec<alloc::string::String> = counts
            .iter()
            .map(|(st, n)| alloc::format!("{n} {st}"))
            .collect();
        eprintln!("net: no free TCP buffer ({})", parts.join(", "));
    }

    /// Listeners keep `BACKLOG` listening sockets. One that could not be replaced at `accept`
    /// (no free buffer then) is replaced once a buffer is free again, and one that fell back to
    /// `Closed` (a handshake reset) listens again. 40 garbage connections on a
    /// headless machine's 20 buffers left sshd's port refusing connections for good.
    fn refill_listeners(&mut self) {
        for i in 0..self.socks.len() {
            let Some(Sock {
                kind: Kind::Listen(port, ready),
                client,
                uid,
                daemon,
                ..
            }) = self.socks[i].as_mut()
            else {
                continue;
            };
            let (port, owner) = (*port, (*client, *uid, *daemon));
            for &(s, _) in ready.iter() {
                let socket = self.sockets.get_mut::<tcp::Socket>(s);
                if socket.state() == tcp::State::Closed {
                    let _ = socket.listen(port);
                }
            }
            let missing = BACKLOG.saturating_sub(ready.len());
            for _ in 0..missing {
                // No free buffer: the oldest closing socket gives its own. Its program closed it
                // and it is only waiting for ACKs; a listener with no socket would refuse every
                // new connection (a burst of 40 connections through VirtualBox's NAT
                // left 18 in CLOSING, and the retries that came with them were reset).
                let new = match self.new_tcp(owner) {
                    Ok(n) => Ok(n),
                    Err(_) if !self.closing.is_empty() => {
                        let (handle, chunk, ..) = self.closing.remove(0);
                        self.drop_tcp(handle, chunk);
                        self.new_tcp(owner)
                    }
                    Err(e) => Err(e),
                };
                let Ok((s, c)) = new else {
                    self.note_no_buffers();
                    return;
                };
                let _ = self.sockets.get_mut::<tcp::Socket>(s).listen(port);
                if let Some(Sock {
                    kind: Kind::Listen(_, ready),
                    ..
                }) = self.socks[i].as_mut()
                {
                    ready.push((s, c));
                }
            }
        }
    }

    /// A connect that failed or timed out frees its socket.
    /// The calls still waiting (not done).
    fn waiting(&self) -> impl Iterator<Item = &Pending> {
        self.pending.iter().filter(|p| p.result.is_none())
    }

    fn finish(&mut self, p: &Pending, r: &Response) {
        if let Wait::Resolve { job } = &p.wait
            && let Some(udp) = job.udp
        {
            drop(self.sockets.remove(udp));
        }
        if let Wait::Trace { udp: Some(udp), .. } = p.wait {
            drop(self.sockets.remove(udp));
        }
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
        // eth1...'s DHCP (its timers: retries, renewal).
        let links = self
            .links
            .iter_mut()
            .filter_map(|l| l.iface.poll_delay(instant(), &l.sockets))
            .map(|d| at + d.total_micros())
            .min();
        // Looped frames left after `pump`'s rounds: run again at once.
        let looped = self
            .nic
            .as_ref()
            .is_some_and(|n| n.has_looped())
            .then_some(at + 1);
        // a plugin's batch past its deadline gets the default.
        let filter = self.nic.as_ref().and_then(|n| n.filter_deadline());
        let next = [stack, looped, links, filter]
            .into_iter()
            .chain(self.waiting().map(|p| p.deadline))
            .chain(self.waiting().map(|p| match &p.wait {
                Wait::Connect {
                    remotes,
                    next,
                    last,
                    ..
                } if *next < remotes.len() => Some(*last + ATTEMPT_DELAY_US),
                _ => None,
            }))
            .chain(self.closing.iter().map(|c| Some(c.2)))
            // A closing socket's shorter wait (CLOSING, LAST-ACK: `reap_closing`); a passed one
            // belongs to another state, and would wake `net` every tick.
            .chain(self.closing.iter().map(|c| {
                Some(c.2.saturating_sub((LINGER_MS - FIN_LINGER_MS) * 1000)).filter(|&t| t > at)
            }))
            // The clock: an attempt's deadline, else the hourly sync; its name lookup's deadline.
            .chain(self.ntp.as_ref().map(|n| {
                Some(if n.deadline != 0 {
                    n.deadline
                } else {
                    n.next_sync
                })
                .filter(|&d| d != 0)
            }))
            .chain(
                self.ntp
                    .as_ref()
                    .and_then(|n| n.job.as_ref())
                    .map(|j| Some(j.deadline).filter(|&d| d != 0)),
            )
            .chain(self.waiting().map(|p| match &p.wait {
                Wait::Resolve { job } if job.deadline != 0 => Some(job.deadline),
                _ => None,
            }))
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
fn apply(iface: &mut Interface, cidr: Ipv4Cidr, gw: Option<Ipv4Addr>, extra: &[Ipv4Cidr]) {
    iface.update_ip_addrs(|addrs| {
        addrs.retain(|a| matches!(a, IpCidr::Ipv6(_)));
        let _ = addrs.push(IpCidr::Ipv4(cidr));
        for &c in extra {
            let _ = addrs.push(IpCidr::Ipv4(c));
        }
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
        // Closing sockets that are done give their buffers back first: after a quiet spell, the
        // first request (a connect) found none free though some could be.
        if self.iface.is_some() {
            self.reap_closing(now_us());
        }
        let (client, key) = (
            client_of(badge),
            [req.op as u64, req.handle, req.offset, req.len],
        );
        if let Some(r) = self.answer(client, key) {
            return Reply::Now(r);
        }
        self.asking = key;
        let reply = match self.handle_request(ctx, badge, req) {
            Ok(r) => r,
            Err(s) => Reply::Now(Response::err(s)),
        };
        // A waiting call may be done at once (data already there): its result now.
        self.pump(ctx);
        if matches!(&reply, Reply::Now(r) if r.status == Status::Pending)
            && let Some(r) = self
                .answer(client, key)
                .filter(|r| r.status != Status::Pending)
        {
            return Reply::Now(r);
        }
        reply
    }

    fn notified(&mut self, ctx: &mut Ctx, bits: u64) {
        // Card 0's nic: frames came, frames were taken, the link changed, or it started again.
        if bits & abi::nic::NOTIFY_FIRST != 0 {
            self.link_changed();
        }
        if bits & abi::NOTIFY_TIMER != 0 {
            self.alarm = None;
        }
        if bits & abi::NOTIFY_CLIENTS != 0 {
            self.forget_ended();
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

/// `/etc/firewall`; without it, or if it does not parse (logged), the defaults:
/// new inbound connections blocked, everything out allowed.
fn firewall_setting() -> firewall::Config {
    match libos::fs::read_to_string("/etc/firewall") {
        Ok(text) => firewall::parse(&text).unwrap_or_else(|e| {
            eprintln!("net: /etc/firewall: {e}; inbound connections blocked");
            firewall::Config::default()
        }),
        Err(_) => firewall::Config::default(),
    }
}

/// `/etc/resolver`: `nameserver = <address>` (up to 3, first), `search = <domain>...`,
/// `timeout = <seconds>`.
fn resolver_settings() -> resolver::Settings {
    let mut r = resolver::Settings::default();
    let text = libos::fs::read_to_string("/etc/resolver").unwrap_or_default();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let Some((key, value)) = line.split_once('=').map(|(k, v)| (k.trim(), v.trim())) else {
            continue;
        };
        match key {
            "nameserver" => match value.parse::<core::net::IpAddr>() {
                Ok(core::net::IpAddr::V4(a)) => r.servers.push(IpAddress::Ipv4(a)),
                Ok(core::net::IpAddr::V6(a)) => r.servers.push(IpAddress::Ipv6(a)),
                Err(_) => eprintln!("net: /etc/resolver: bad nameserver {value:?}"),
            },
            "search" => r.search.extend(value.split_whitespace().map(String::from)),
            "timeout" => {
                if let Ok(s) = value.parse::<u64>() {
                    r.timeout_us = s.clamp(1, 30) * 1_000_000;
                }
            }
            _ => eprintln!("net: /etc/resolver: unknown key {key:?}"),
        }
    }
    r.servers.truncate(3);
    r
}

/// `/etc/hostname`: one line, the machine's name (`seos` if none).
fn hostname_setting() -> String {
    let text = libos::fs::read_to_string("/etc/hostname").unwrap_or_default();
    let name = text.lines().next().unwrap_or("").trim();
    if valid_hostname(name) {
        name.into()
    } else {
        String::from("seos")
    }
}

/// A host name: 1-63 letters, digits and hyphens, not starting or ending with a hyphen.
fn valid_hostname(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-')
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
fn main(args: libos::Args) -> i64 {
    if let Some(n) = args
        .iter()
        .find_map(|a| a.strip_prefix("tcp_buffers="))
        .and_then(|v| v.parse::<usize>().ok())
    {
        TCP_CHUNKS.store(
            n.clamp(4, MAX_SOCKETS),
            core::sync::atomic::Ordering::Relaxed,
        );
    }
    let mut net = setup();
    server::run_passive(&mut *net)
}

/// Card 0's shared region once its `nic` has set the card up, and the card's MAC address. init
/// starts the `nic`s right after net: wait for it, at most 5 s.
/// The cards init gave (eth0 first), each once its `nic` has set it up: up to 5 s in all. A
/// card whose `nic` is not up by then is left out, with those after it.
fn cards() -> Result<Vec<(nic::Port, [u8; 6])>, String> {
    let n = net_page().ports.load(Ordering::Acquire) as usize;
    if n == 0 {
        return Err(String::from("no network card"));
    }
    let mut cards = Vec::new();
    for _ in 0..500 {
        while cards.len() < n {
            let port = nic::Port { index: cards.len() };
            let Some(mac) = port.mac() else { break };
            cards.push((port, mac));
        }
        if cards.len() == n {
            break;
        }
        let _ = libos::sleep(core::time::Duration::from_millis(10));
    }
    if cards.is_empty() {
        return Err(String::from("the card's nic did not start"));
    }
    Ok(cards)
}

/// Memory for the TCP buffers: scratch memory from init, a whole 2 MiB large page (one CSlot of
/// init's, as the DMA region it replaces) once `len` is past half of one; the heap's 4 KiB pages
/// would take one each, about 400.
fn tcp_memory(len: usize) -> usize {
    const LARGE: usize = 2 << 20;
    let len = if len > LARGE / 2 {
        len.next_multiple_of(LARGE)
    } else {
        len
    };
    match libos::Scratch::new(len) {
        Ok(mut s) => {
            let base = s.bytes().as_mut_ptr() as usize;
            core::mem::forget(s); // for net's whole life
            base
        }
        Err(e) => panic!("net: no memory for TCP buffers: {e:?}"),
    }
}

/// Everything before the event loop, in its own frame: building the interface and the card
/// takes tens of KiB of stack, which the loop must not keep (net has 64 KiB).
#[inline(never)]
fn setup() -> Box<Net> {
    let icmp_buffer =
        || icmp::PacketBuffer::new(vec![icmp::PacketMetadata::EMPTY; 8], vec![0; 2 * PING_MAX]);
    let mut sockets = SocketSet::new(vec![]);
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
    let mdns = {
        let buffer = || udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0; 4096]);
        let mut socket = udp::Socket::new(buffer(), buffer());
        let _ = socket.bind(resolver::MDNS_PORT);
        sockets.add(socket)
    };
    let chunks = tcp_chunks();
    let mut net = Net {
        nic: None,
        iface: None,
        sockets,
        socks: (0..MAX_SOCKETS).map(|_| None).collect(),
        chunks: Chunks {
            base: tcp_memory(chunks * 2 * TCP_BUF),
            used: vec![false; chunks],
        },
        closing: Vec::new(),
        no_buffers_noted: 0,
        pending: Vec::new(),
        asking: [0; 4],
        dhcp: None,
        links: Vec::new(),
        resolver: resolver::Settings::default(),
        cache: resolver::Cache::default(),
        dhcp_domain: None,
        hostname: String::from("seos"),
        icmp,
        ident,
        info: abi::NetInfo::default(),
        alarm: None,
        // Where the last `net` left off, if this one started again (`NetPage::next_port`).
        next_port: Cell::new(match net_page().next_port.load(Ordering::Relaxed) {
            p if (EPHEMERAL as u32..=u16::MAX as u32).contains(&p) => p as u16,
            _ => EPHEMERAL + (now_us() % 1000) as u16,
        }),
        ntp: None,
        armed: Vec::new(),
        raw4,
        raw6,
        addrs: Vec::new(),
        mdns,
        traces: Vec::new(),
        trace_seq: 0x8000,
    };
    // Read before taking the interrupt line: from then on net must never wait for fs, which may
    // be waiting for the disk's interrupt on the same line, that net would have to acknowledge.
    let (settings, ntp_server) = settings();
    net.ntp = ntp_server.and_then(|s| ntp::Ntp::new(&s));
    net.resolver = resolver_settings();
    net.hostname = hostname_setting();
    let fw = firewall_setting();
    match cards() {
        Ok(cards) => {
            let macs: Vec<[u8; 6]> = cards.iter().map(|c| c.1).collect();
            let mac = macs[0];
            let mut nic = Nic::new(cards);
            nic.fw.borrow_mut().config = fw;
            let link = nic.link_up(0) as u8;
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
            for group in [MDNS_V4, MDNS_V6] {
                let _ = iface.join_multicast_group(group);
            }
            net.info.mac = mac;
            net.info.link = link;
            println!(
                "net: eth0 {} (nic), link {}, {chunks} TCP buffers",
                EthernetAddress(mac),
                if link == 1 { "up" } else { "down" }
            );
            for (k, m) in macs.iter().enumerate().skip(1) {
                let up = if nic.link_up(k) { "up" } else { "down" };
                println!("net: eth{k} {} (nic), link {up}", EthernetAddress(*m));
                let config = Config::new(HardwareAddress::Ethernet(EthernetAddress(*m)));
                let mut dev = nic::LinkDevice { nic: &nic, k };
                let iface = Box::new(Interface::new(config, &mut dev, instant()));
                let mut sockets = SocketSet::new(Vec::new());
                let dhcp = sockets.add(dhcpv4::Socket::new());
                net.links.push(LinkDhcp {
                    iface,
                    sockets,
                    dhcp,
                    addr: None,
                });
            }
            net.nic = Some(nic);
            net.iface = Some(iface);
            match settings {
                Some((cidr, gw, dns)) => {
                    apply(net.iface.as_mut().unwrap(), cidr, gw, &[]);
                    net.info.config = 2;
                    net.set_addresses(cidr, gw, dns);
                    println!("net: {cidr} (static)");
                }
                None => {
                    // Ask for the MTU, NTP servers and the domain too; tell our name (12).
                    let mut dhcp = dhcpv4::Socket::new();
                    dhcp.set_parameter_request_list(&[1, 3, 6, 15, 26, 42]);
                    let name: &'static [u8] =
                        Box::leak(net.hostname.clone().into_bytes().into_boxed_slice());
                    let options: &'static [smoltcp::wire::DhcpOption<'static>] =
                        Box::leak(Box::new([smoltcp::wire::DhcpOption {
                            kind: 12,
                            data: name,
                        }]));
                    dhcp.set_outgoing_options(options);
                    net.dhcp = Some(net.sockets.add(dhcp));
                }
            }
            // The first run of the stack (DHCP starts) comes with this alarm.
            let devices = libos::Handle::from_slot(abi::CAP_DEVICES);
            let _ = devices.call(Op::Control, abi::devices::ALARM, 1, 1);
        }
        Err(e) => eprintln!("net: {e}; sockets will fail"),
    }
    Box::new(net)
}
