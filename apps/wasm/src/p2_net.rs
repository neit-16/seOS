//! `wasi:sockets` for components (ADR-43): TCP, UDP and name lookup, allowed by the
//! module's `net` rules as Preview 1's `seos` sockets are (ADR-38), with UDP rules added.
//!
//! - Preview 2 connects to addresses, while rules may name hosts: a name the component looked
//!   up (`ip-name-lookup`, itself allowed only for names a `connect` rule covers) lets it reach
//!   the addresses it gave.
//! - A TCP socket's connection or listener is a descriptor of Preview 1's table, shared with its
//!   streams; it closes when the socket and both streams are gone (`State::release`).
//! - `start-*` does the work and `finish-*` reports it: seOS's sockets block, and the component
//!   then never sees `would-block` there.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use libos::net::{TcpListener, TcpStream};
use sandbox::Proto;
use wasmtime::component::Resource;

use crate::files::Entry;
use crate::p2::wasi::sockets::network::{
    self as n, ErrorCode, IpAddress, IpAddressFamily, IpSocketAddress, Ipv4SocketAddress,
    Ipv6SocketAddress,
};
use crate::p2::wasi::sockets::{
    instance_network, ip_name_lookup, tcp, tcp_create_socket, udp, udp_create_socket,
};
use crate::p2::{Input, IoError, Output, Pollable, State};

/// `wasi:sockets/network.network`: the network the `net` rules allow.
pub struct Network;

/// `wasi:sockets/tcp.tcp-socket`.
pub struct TcpSocket {
    family: IpAddressFamily,
    /// The port `start-bind` took (0: any).
    bound: Option<u16>,
    /// What `start-*` did, for `finish-*`: a bind, a connection's descriptor, a listener's.
    pending: Option<Pending>,
    /// Its connection or listener, once there is one (a descriptor of `Files`).
    fd: Option<u32>,
    listening: bool,
    keep_alive: bool,
}

enum Pending {
    Bind,
    Connect(Result<u32, ErrorCode>),
    Listen(Result<u32, ErrorCode>),
}

/// `wasi:sockets/udp.udp-socket`, and its datagram streams.
pub struct UdpSocket {
    family: IpAddressFamily,
    sock: Option<Arc<libos::net::UdpSocket>>,
    bind_started: bool,
}
pub struct InDatagrams {
    sock: Arc<libos::net::UdpSocket>,
    remote: Option<SocketAddr>,
}
pub struct OutDatagrams {
    sock: Arc<libos::net::UdpSocket>,
    remote: Option<SocketAddr>,
}

/// `wasi:sockets/ip-name-lookup.resolve-address-stream`.
pub struct Lookup(alloc::vec::IntoIter<IpAddr>);

/// `error-code`, or a trap.
pub enum SockError {
    Code(ErrorCode),
    Trap(wasmtime::Error),
}

impl From<wasmtime::Error> for SockError {
    fn from(e: wasmtime::Error) -> SockError {
        SockError::Trap(e)
    }
}

impl From<wasmtime::component::ResourceTableError> for SockError {
    fn from(e: wasmtime::component::ResourceTableError) -> SockError {
        SockError::Trap(wasmtime::Error::new(e))
    }
}

impl From<ErrorCode> for SockError {
    fn from(c: ErrorCode) -> SockError {
        SockError::Code(c)
    }
}

/// What a socket call of `libos` answered, as an `error-code`.
pub fn code(e: libos::Error) -> ErrorCode {
    use libos::Error::*;
    match e {
        Refused => ErrorCode::ConnectionRefused,
        TimedOut => ErrorCode::Timeout,
        Closed => ErrorCode::ConnectionReset,
        WouldBlock => ErrorCode::WouldBlock,
        Exists => ErrorCode::AddressInUse,
        NotPermitted => ErrorCode::AccessDenied,
        NoMemory => ErrorCode::OutOfMemory,
        BadRequest | TooLarge => ErrorCode::InvalidArgument,
        NotFound => ErrorCode::NameUnresolvable,
        _ => ErrorCode::Unknown,
    }
}

fn to_ip(a: IpAddress) -> IpAddr {
    match a {
        IpAddress::Ipv4((a, b, c, d)) => IpAddr::V4(Ipv4Addr::new(a, b, c, d)),
        IpAddress::Ipv6((a, b, c, d, e, f, g, h)) => {
            IpAddr::V6(Ipv6Addr::new(a, b, c, d, e, f, g, h))
        }
    }
}

fn from_ip(ip: IpAddr) -> IpAddress {
    match ip {
        IpAddr::V4(v) => {
            let [a, b, c, d] = v.octets();
            IpAddress::Ipv4((a, b, c, d))
        }
        IpAddr::V6(v) => {
            let s = v.segments();
            IpAddress::Ipv6((s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]))
        }
    }
}

fn to_addr(a: IpSocketAddress) -> SocketAddr {
    match a {
        IpSocketAddress::Ipv4(v) => SocketAddr::new(to_ip(IpAddress::Ipv4(v.address)), v.port),
        IpSocketAddress::Ipv6(v) => SocketAddr::new(to_ip(IpAddress::Ipv6(v.address)), v.port),
    }
}

fn from_addr(a: SocketAddr) -> IpSocketAddress {
    match from_ip(a.ip()) {
        IpAddress::Ipv4(address) => IpSocketAddress::Ipv4(Ipv4SocketAddress {
            port: a.port(),
            address,
        }),
        IpAddress::Ipv6(address) => IpSocketAddress::Ipv6(Ipv6SocketAddress {
            port: a.port(),
            flow_info: 0,
            address,
            scope_id: 0,
        }),
    }
}

fn family_of(a: &IpSocketAddress) -> IpAddressFamily {
    match a {
        IpSocketAddress::Ipv4(_) => IpAddressFamily::Ipv4,
        IpSocketAddress::Ipv6(_) => IpAddressFamily::Ipv6,
    }
}

impl State {
    /// Whether the rules let the component reach `to` by `proto`: the address itself, or a name
    /// it looked up that gave this address.
    fn may_reach(&self, proto: Proto, to: SocketAddr) -> bool {
        let grants = &self.wasi.files.grants;
        let ip = alloc::format!("{}", to.ip());
        grants.may_connect(proto, &ip, to.port())
            || self
                .names
                .iter()
                .any(|(a, name)| *a == to.ip() && grants.may_connect(proto, name, to.port()))
    }

    /// One more holder of socket descriptor `fd` (the socket or one of its streams).
    pub(crate) fn hold(&mut self, fd: u32) {
        *self.holders.entry(fd).or_insert(0) += 1;
    }

    /// One holder less: the last closes the descriptor.
    pub(crate) fn release(&mut self, fd: u32) {
        let left = self.holders.get_mut(&fd).map(|n| {
            *n -= 1;
            *n
        });
        if left == Some(0) {
            self.holders.remove(&fd);
            if let Some(slot) = self.wasi.files.fds.get_mut(fd as usize) {
                *slot = None;
            }
        }
    }

    /// Socket descriptor `fd`'s connection.
    pub(crate) fn stream(&mut self, fd: u32) -> Result<&mut TcpStream, libos::Error> {
        match self.wasi.files.get(fd) {
            Some(Entry::Stream(s)) => Ok(s),
            _ => Err(libos::Error::BadHandle),
        }
    }

    /// The input and output streams of connection `fd`.
    fn streams(&mut self, fd: u32) -> wasmtime::Result<(Resource<Input>, Resource<Output>)> {
        self.hold(fd);
        self.hold(fd);
        Ok((
            self.table.push(Input::Socket { fd })?,
            self.table.push(Output::Socket { fd })?,
        ))
    }

    fn tcp(&mut self, s: &Resource<TcpSocket>) -> Result<&mut TcpSocket, SockError> {
        Ok(self.table.get_mut(s)?)
    }
}

impl n::Host for State {
    fn convert_error_code(&mut self, e: SockError) -> wasmtime::Result<ErrorCode> {
        match e {
            SockError::Code(c) => Ok(c),
            SockError::Trap(e) => Err(e),
        }
    }
    fn network_error_code(&mut self, _e: Resource<IoError>) -> wasmtime::Result<Option<ErrorCode>> {
        Ok(None)
    }
}

impl n::HostNetwork for State {
    fn drop(&mut self, r: Resource<Network>) -> wasmtime::Result<()> {
        self.table.delete(r)?;
        Ok(())
    }
}

impl instance_network::Host for State {
    fn instance_network(&mut self) -> wasmtime::Result<Resource<Network>> {
        Ok(self.table.push(Network)?)
    }
}

impl ip_name_lookup::Host for State {
    fn resolve_addresses(
        &mut self,
        _net: Resource<Network>,
        name: String,
    ) -> Result<Resource<Lookup>, SockError> {
        let literal = name.parse::<IpAddr>().ok();
        if literal.is_none() && !self.wasi.files.grants.may_resolve(&name) {
            return Err(ErrorCode::AccessDenied.into());
        }
        let list = match literal {
            Some(ip) => alloc::vec![ip],
            None => libos::net::resolve_all(&name).map_err(code)?,
        };
        if list.is_empty() {
            return Err(ErrorCode::NameUnresolvable.into());
        }
        for ip in &list {
            if !self.names.iter().any(|(a, n)| a == ip && *n == name) {
                self.names.push((*ip, name.clone()));
            }
        }
        Ok(self.table.push(Lookup(list.into_iter()))?)
    }
}

impl ip_name_lookup::HostResolveAddressStream for State {
    fn resolve_next_address(
        &mut self,
        s: Resource<Lookup>,
    ) -> Result<Option<IpAddress>, SockError> {
        Ok(self.table.get_mut(&s)?.0.next().map(from_ip))
    }
    fn subscribe(&mut self, _s: Resource<Lookup>) -> wasmtime::Result<Resource<Pollable>> {
        Ok(self.table.push(Pollable::Ready)?)
    }
    fn drop(&mut self, s: Resource<Lookup>) -> wasmtime::Result<()> {
        self.table.delete(s)?;
        Ok(())
    }
}

impl tcp_create_socket::Host for State {
    fn create_tcp_socket(
        &mut self,
        family: IpAddressFamily,
    ) -> Result<Resource<TcpSocket>, SockError> {
        Ok(self.table.push(TcpSocket {
            family,
            bound: None,
            pending: None,
            fd: None,
            listening: false,
            keep_alive: false,
        })?)
    }
}

impl tcp::Host for State {}

impl tcp::HostTcpSocket for State {
    fn start_bind(
        &mut self,
        s: Resource<TcpSocket>,
        _net: Resource<Network>,
        local: IpSocketAddress,
    ) -> Result<(), SockError> {
        let t = self.tcp(&s)?;
        if t.bound.is_some() || t.pending.is_some() || t.fd.is_some() {
            return Err(ErrorCode::InvalidState.into());
        }
        if family_of(&local) != t.family {
            return Err(ErrorCode::InvalidArgument.into());
        }
        // seOS listens on every address: the address is the family's only.
        t.bound = Some(to_addr(local).port());
        t.pending = Some(Pending::Bind);
        Ok(())
    }
    fn finish_bind(&mut self, s: Resource<TcpSocket>) -> Result<(), SockError> {
        let t = self.tcp(&s)?;
        match t.pending.take() {
            Some(Pending::Bind) => Ok(()),
            other => {
                t.pending = other;
                Err(ErrorCode::NotInProgress.into())
            }
        }
    }
    fn start_connect(
        &mut self,
        s: Resource<TcpSocket>,
        _net: Resource<Network>,
        remote: IpSocketAddress,
    ) -> Result<(), SockError> {
        let family = {
            let t = self.tcp(&s)?;
            if t.pending.is_some() || t.fd.is_some() || t.listening {
                return Err(ErrorCode::InvalidState.into());
            }
            t.family
        };
        if family_of(&remote) != family {
            return Err(ErrorCode::InvalidArgument.into());
        }
        let to = to_addr(remote);
        if to.port() == 0 || to.ip().is_unspecified() {
            return Err(ErrorCode::InvalidArgument.into());
        }
        let done = if !self.may_reach(Proto::Tcp, to) {
            Err(ErrorCode::AccessDenied)
        } else {
            match TcpStream::connect(to, None) {
                Ok(c) => self
                    .wasi
                    .files
                    .add(Entry::Stream(c), 0)
                    .map_err(|_| ErrorCode::NewSocketLimit),
                Err(e) => Err(code(e)),
            }
        };
        self.tcp(&s)?.pending = Some(Pending::Connect(done));
        Ok(())
    }
    fn finish_connect(
        &mut self,
        s: Resource<TcpSocket>,
    ) -> Result<(Resource<Input>, Resource<Output>), SockError> {
        let t = self.tcp(&s)?;
        let fd = match t.pending.take() {
            Some(Pending::Connect(r)) => r?,
            other => {
                t.pending = other;
                return Err(ErrorCode::NotInProgress.into());
            }
        };
        t.fd = Some(fd);
        self.hold(fd);
        Ok(self.streams(fd)?)
    }
    fn start_listen(&mut self, s: Resource<TcpSocket>) -> Result<(), SockError> {
        let port = {
            let t = self.tcp(&s)?;
            if t.pending.is_some() || t.fd.is_some() {
                return Err(ErrorCode::InvalidState.into());
            }
            // Listening needs a bound port; seOS picks none by itself.
            match t.bound {
                Some(p) if p != 0 => p,
                Some(_) => return Err(ErrorCode::NotSupported.into()),
                None => return Err(ErrorCode::InvalidState.into()),
            }
        };
        let done = if !self.wasi.files.grants.may_listen(Proto::Tcp, port) {
            Err(ErrorCode::AccessDenied)
        } else {
            match TcpListener::bind(port) {
                Ok(l) => self
                    .wasi
                    .files
                    .add(Entry::Listener(l), 0)
                    .map_err(|_| ErrorCode::NewSocketLimit),
                Err(e) => Err(code(e)),
            }
        };
        self.tcp(&s)?.pending = Some(Pending::Listen(done));
        Ok(())
    }
    fn finish_listen(&mut self, s: Resource<TcpSocket>) -> Result<(), SockError> {
        let t = self.tcp(&s)?;
        let fd = match t.pending.take() {
            Some(Pending::Listen(r)) => r?,
            other => {
                t.pending = other;
                return Err(ErrorCode::NotInProgress.into());
            }
        };
        t.fd = Some(fd);
        t.listening = true;
        self.hold(fd);
        Ok(())
    }
    fn accept(
        &mut self,
        s: Resource<TcpSocket>,
    ) -> Result<(Resource<TcpSocket>, Resource<Input>, Resource<Output>), SockError> {
        let t = self.tcp(&s)?;
        let (family, fd) = match (t.listening, t.fd) {
            (true, Some(fd)) => (t.family, fd),
            _ => return Err(ErrorCode::InvalidState.into()),
        };
        let Some(Entry::Listener(l)) = self.wasi.files.get(fd) else {
            return Err(ErrorCode::InvalidState.into());
        };
        let _ = l.set_nonblocking(true);
        let (conn, _) = l.accept().map_err(code)?;
        let fd = self
            .wasi
            .files
            .add(Entry::Stream(conn), 0)
            .map_err(|_| ErrorCode::NewSocketLimit)?;
        let sock = self.table.push(TcpSocket {
            family,
            bound: None,
            pending: None,
            fd: Some(fd),
            listening: false,
            keep_alive: false,
        })?;
        self.hold(fd);
        let (i, o) = self.streams(fd)?;
        Ok((sock, i, o))
    }
    fn local_address(&mut self, s: Resource<TcpSocket>) -> Result<IpSocketAddress, SockError> {
        let fd = self.tcp(&s)?.fd.ok_or(ErrorCode::InvalidState)?;
        let a = match self.wasi.files.get(fd) {
            Some(Entry::Stream(c)) => c.local_addr(),
            Some(Entry::Listener(l)) => l.local_addr(),
            _ => return Err(ErrorCode::InvalidState.into()),
        };
        Ok(from_addr(a.map_err(code)?))
    }
    fn remote_address(&mut self, s: Resource<TcpSocket>) -> Result<IpSocketAddress, SockError> {
        let fd = self.tcp(&s)?.fd.ok_or(ErrorCode::InvalidState)?;
        let a = self.stream(fd).and_then(|c| c.peer_addr()).map_err(code)?;
        Ok(from_addr(a))
    }
    fn is_listening(&mut self, s: Resource<TcpSocket>) -> wasmtime::Result<bool> {
        Ok(self.table.get(&s)?.listening)
    }
    fn address_family(&mut self, s: Resource<TcpSocket>) -> wasmtime::Result<IpAddressFamily> {
        Ok(self.table.get(&s)?.family)
    }
    fn set_listen_backlog_size(
        &mut self,
        _s: Resource<TcpSocket>,
        v: u64,
    ) -> Result<(), SockError> {
        if v == 0 {
            return Err(ErrorCode::InvalidArgument.into());
        }
        Ok(())
    }
    fn keep_alive_enabled(&mut self, s: Resource<TcpSocket>) -> Result<bool, SockError> {
        Ok(self.tcp(&s)?.keep_alive)
    }
    fn set_keep_alive_enabled(
        &mut self,
        s: Resource<TcpSocket>,
        on: bool,
    ) -> Result<(), SockError> {
        let t = self.tcp(&s)?;
        t.keep_alive = on;
        if let Some(fd) = t.fd
            && let Ok(c) = self.stream(fd)
        {
            let every = on.then_some(core::time::Duration::from_secs(75));
            c.set_keepalive(every).map_err(code)?;
        }
        Ok(())
    }
    fn keep_alive_idle_time(&mut self, _s: Resource<TcpSocket>) -> Result<u64, SockError> {
        Ok(75_000_000_000)
    }
    fn set_keep_alive_idle_time(
        &mut self,
        _s: Resource<TcpSocket>,
        v: u64,
    ) -> Result<(), SockError> {
        if v == 0 {
            return Err(ErrorCode::InvalidArgument.into());
        }
        Ok(())
    }
    fn keep_alive_interval(&mut self, _s: Resource<TcpSocket>) -> Result<u64, SockError> {
        Ok(75_000_000_000)
    }
    fn set_keep_alive_interval(
        &mut self,
        _s: Resource<TcpSocket>,
        v: u64,
    ) -> Result<(), SockError> {
        if v == 0 {
            return Err(ErrorCode::InvalidArgument.into());
        }
        Ok(())
    }
    fn keep_alive_count(&mut self, _s: Resource<TcpSocket>) -> Result<u32, SockError> {
        Ok(9)
    }
    fn set_keep_alive_count(&mut self, _s: Resource<TcpSocket>, v: u32) -> Result<(), SockError> {
        if v == 0 {
            return Err(ErrorCode::InvalidArgument.into());
        }
        Ok(())
    }
    fn hop_limit(&mut self, _s: Resource<TcpSocket>) -> Result<u8, SockError> {
        Ok(64)
    }
    fn set_hop_limit(&mut self, _s: Resource<TcpSocket>, v: u8) -> Result<(), SockError> {
        if v == 0 {
            return Err(ErrorCode::InvalidArgument.into());
        }
        Ok(())
    }
    fn receive_buffer_size(&mut self, _s: Resource<TcpSocket>) -> Result<u64, SockError> {
        Ok(64 << 10)
    }
    fn set_receive_buffer_size(
        &mut self,
        _s: Resource<TcpSocket>,
        v: u64,
    ) -> Result<(), SockError> {
        if v == 0 {
            return Err(ErrorCode::InvalidArgument.into());
        }
        Ok(())
    }
    fn send_buffer_size(&mut self, _s: Resource<TcpSocket>) -> Result<u64, SockError> {
        Ok(64 << 10)
    }
    fn set_send_buffer_size(&mut self, _s: Resource<TcpSocket>, v: u64) -> Result<(), SockError> {
        if v == 0 {
            return Err(ErrorCode::InvalidArgument.into());
        }
        Ok(())
    }
    fn subscribe(&mut self, s: Resource<TcpSocket>) -> wasmtime::Result<Resource<Pollable>> {
        let t = self.table.get(&s)?;
        let p = match t.fd.map(|fd| (fd, self.wasi.files.get(fd))) {
            Some((_, Some(Entry::Listener(l)))) => Pollable::Io(l.source(), libos::poll::READ),
            _ => Pollable::Ready,
        };
        Ok(self.table.push(p)?)
    }
    fn shutdown(
        &mut self,
        s: Resource<TcpSocket>,
        how: tcp::ShutdownType,
    ) -> Result<(), SockError> {
        let fd = self.tcp(&s)?.fd.ok_or(ErrorCode::InvalidState)?;
        let how = match how {
            tcp::ShutdownType::Receive => libos::net::Shutdown::Read,
            tcp::ShutdownType::Send => libos::net::Shutdown::Write,
            tcp::ShutdownType::Both => libos::net::Shutdown::Both,
        };
        self.stream(fd)
            .and_then(|c| c.shutdown(how))
            .map_err(|e| code(e).into())
    }
    fn drop(&mut self, s: Resource<TcpSocket>) -> wasmtime::Result<()> {
        let t = self.table.delete(s)?;
        if let Some(fd) = t.fd {
            self.release(fd);
        }
        // A connection or listener made but never finished.
        if let Some(Pending::Connect(Ok(fd)) | Pending::Listen(Ok(fd))) = t.pending {
            self.hold(fd);
            self.release(fd);
        }
        Ok(())
    }
}

impl udp_create_socket::Host for State {
    fn create_udp_socket(
        &mut self,
        family: IpAddressFamily,
    ) -> Result<Resource<UdpSocket>, SockError> {
        Ok(self.table.push(UdpSocket {
            family,
            sock: None,
            bind_started: false,
        })?)
    }
}

impl udp::Host for State {}

impl udp::HostUdpSocket for State {
    fn start_bind(
        &mut self,
        s: Resource<UdpSocket>,
        _net: Resource<Network>,
        local: IpSocketAddress,
    ) -> Result<(), SockError> {
        let u = self.table.get(&s)?;
        if u.sock.is_some() || u.bind_started {
            return Err(ErrorCode::InvalidState.into());
        }
        if family_of(&local) != u.family {
            return Err(ErrorCode::InvalidArgument.into());
        }
        let port = to_addr(local).port();
        // Port 0 (any) is a client's: what it may send is checked per datagram.
        if port != 0 && !self.wasi.files.grants.may_listen(Proto::Udp, port) {
            return Err(ErrorCode::AccessDenied.into());
        }
        let sock = libos::net::UdpSocket::bind(port).map_err(code)?;
        let u = self.table.get_mut(&s)?;
        u.sock = Some(Arc::new(sock));
        u.bind_started = true;
        Ok(())
    }
    fn finish_bind(&mut self, s: Resource<UdpSocket>) -> Result<(), SockError> {
        let u = self.table.get_mut(&s)?;
        if !u.bind_started {
            return Err(ErrorCode::NotInProgress.into());
        }
        u.bind_started = false;
        Ok(())
    }
    fn stream(
        &mut self,
        s: Resource<UdpSocket>,
        remote: Option<IpSocketAddress>,
    ) -> Result<(Resource<InDatagrams>, Resource<OutDatagrams>), SockError> {
        let sock = self
            .table
            .get(&s)?
            .sock
            .clone()
            .ok_or(ErrorCode::InvalidState)?;
        let remote = remote.map(to_addr);
        if let Some(to) = remote
            && !self.may_reach(Proto::Udp, to)
        {
            return Err(ErrorCode::AccessDenied.into());
        }
        Ok((
            self.table.push(InDatagrams {
                sock: sock.clone(),
                remote,
            })?,
            self.table.push(OutDatagrams { sock, remote })?,
        ))
    }
    fn local_address(&mut self, s: Resource<UdpSocket>) -> Result<IpSocketAddress, SockError> {
        let u = self.table.get(&s)?;
        let sock = u.sock.as_ref().ok_or(ErrorCode::InvalidState)?;
        Ok(from_addr(sock.local_addr().map_err(code)?))
    }
    fn remote_address(&mut self, _s: Resource<UdpSocket>) -> Result<IpSocketAddress, SockError> {
        // Remote addresses are the streams' (`stream`), not kept on the socket here.
        Err(ErrorCode::InvalidState.into())
    }
    fn address_family(&mut self, s: Resource<UdpSocket>) -> wasmtime::Result<IpAddressFamily> {
        Ok(self.table.get(&s)?.family)
    }
    fn unicast_hop_limit(&mut self, _s: Resource<UdpSocket>) -> Result<u8, SockError> {
        Ok(64)
    }
    fn set_unicast_hop_limit(&mut self, _s: Resource<UdpSocket>, v: u8) -> Result<(), SockError> {
        if v == 0 {
            return Err(ErrorCode::InvalidArgument.into());
        }
        Ok(())
    }
    fn receive_buffer_size(&mut self, _s: Resource<UdpSocket>) -> Result<u64, SockError> {
        Ok(64 << 10)
    }
    fn set_receive_buffer_size(
        &mut self,
        _s: Resource<UdpSocket>,
        v: u64,
    ) -> Result<(), SockError> {
        if v == 0 {
            return Err(ErrorCode::InvalidArgument.into());
        }
        Ok(())
    }
    fn send_buffer_size(&mut self, _s: Resource<UdpSocket>) -> Result<u64, SockError> {
        Ok(64 << 10)
    }
    fn set_send_buffer_size(&mut self, _s: Resource<UdpSocket>, v: u64) -> Result<(), SockError> {
        if v == 0 {
            return Err(ErrorCode::InvalidArgument.into());
        }
        Ok(())
    }
    fn subscribe(&mut self, s: Resource<UdpSocket>) -> wasmtime::Result<Resource<Pollable>> {
        let p = match &self.table.get(&s)?.sock {
            Some(sock) => Pollable::Io(sock.source(), libos::poll::READ),
            None => Pollable::Ready,
        };
        Ok(self.table.push(p)?)
    }
    fn drop(&mut self, s: Resource<UdpSocket>) -> wasmtime::Result<()> {
        self.table.delete(s)?;
        Ok(())
    }
}

impl udp::HostIncomingDatagramStream for State {
    fn receive(
        &mut self,
        s: Resource<InDatagrams>,
        max: u64,
    ) -> Result<Vec<udp::IncomingDatagram>, SockError> {
        let d = self.table.get(&s)?;
        let (sock, remote) = (d.sock.clone(), d.remote);
        let _ = sock.set_nonblocking(true);
        let mut out = Vec::new();
        let mut buf = alloc::vec![0u8; 65_507];
        while (out.len() as u64) < max.min(64) {
            match sock.recv_from(&mut buf) {
                Ok((n, from)) => {
                    // A connected stream takes its peer's datagrams only.
                    if remote.is_none_or(|r| r == from) {
                        out.push(udp::IncomingDatagram {
                            data: buf[..n].to_vec(),
                            remote_address: from_addr(from),
                        });
                    }
                }
                Err(libos::Error::WouldBlock | libos::Error::TimedOut) => break,
                Err(e) => return Err(code(e).into()),
            }
        }
        Ok(out)
    }
    fn subscribe(&mut self, s: Resource<InDatagrams>) -> wasmtime::Result<Resource<Pollable>> {
        let source = self.table.get(&s)?.sock.source();
        Ok(self.table.push(Pollable::Io(source, libos::poll::READ))?)
    }
    fn drop(&mut self, s: Resource<InDatagrams>) -> wasmtime::Result<()> {
        self.table.delete(s)?;
        Ok(())
    }
}

impl udp::HostOutgoingDatagramStream for State {
    fn check_send(&mut self, _s: Resource<OutDatagrams>) -> Result<u64, SockError> {
        Ok(64)
    }
    fn send(
        &mut self,
        s: Resource<OutDatagrams>,
        list: Vec<udp::OutgoingDatagram>,
    ) -> Result<u64, SockError> {
        let d = self.table.get(&s)?;
        let (sock, remote) = (d.sock.clone(), d.remote);
        let mut sent = 0;
        for g in list {
            let to = match (g.remote_address.map(to_addr), remote) {
                (Some(to), Some(r)) if to != r => return Err(ErrorCode::InvalidArgument.into()),
                (Some(to), _) | (None, Some(to)) => to,
                (None, None) => return Err(ErrorCode::InvalidArgument.into()),
            };
            if !self.may_reach(Proto::Udp, to) {
                return Err(ErrorCode::AccessDenied.into());
            }
            match sock.send_to(&g.data, to) {
                Ok(_) => sent += 1,
                Err(libos::Error::TooLarge) => return Err(ErrorCode::DatagramTooLarge.into()),
                Err(e) if sent == 0 => return Err(code(e).into()),
                Err(_) => break,
            }
        }
        Ok(sent)
    }
    fn subscribe(&mut self, _s: Resource<OutDatagrams>) -> wasmtime::Result<Resource<Pollable>> {
        Ok(self.table.push(Pollable::Ready)?)
    }
    fn drop(&mut self, s: Resource<OutDatagrams>) -> wasmtime::Result<()> {
        self.table.delete(s)?;
        Ok(())
    }
}
