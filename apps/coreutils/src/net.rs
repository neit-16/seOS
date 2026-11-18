//! Network commands: ifconfig, ping, httpd, nc, ss (`fetch` is its own
//! program).

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::net::Ipv4Addr;
use core::time::Duration;

use libos::net::{TcpListener, TcpStream, UdpSocket};
use libos::{Error, eprintln, fs, println};

use crate::{fail, usage};

pub fn run(name: &str, args: &[&str]) -> i64 {
    match name {
        "ifconfig" => ifconfig(),
        "ping" => ping(args),
        "httpd" => httpd(args),
        "nc" => nc(args),
        "ss" => ss(args),
        "ip" => ip(args),
        "hostname" => hostname(args),
        _ => 127,
    }
}

fn ifconfig() -> i64 {
    let i = match libos::sys::net_info() {
        Ok(i) => i,
        Err(e) => return fail("ifconfig", "net", e),
    };
    let mac: Vec<String> = i.mac.iter().map(|b| format!("{b:02x}")).collect();
    println!(
        "eth0: link {}, MAC {}",
        if i.link == 1 { "up" } else { "down" },
        mac.join(":")
    );
    let how = match i.config {
        1 => "DHCP",
        2 => "static",
        _ => "no address yet",
    };
    println!("  inet {}/{} ({how})", Ipv4Addr::from_bits(i.ip), i.prefix);
    println!(
        "  gateway {}  DNS {}",
        Ipv4Addr::from_bits(i.gateway),
        Ipv4Addr::from_bits(i.dns)
    );
    for (a, p) in i.ip6.iter().zip(i.prefix6) {
        if *a != [0; 16] {
            let a = core::net::Ipv6Addr::from(*a);
            let scope = if a.is_unicast_link_local() {
                "link"
            } else {
                "global"
            };
            println!("  inet6 {a}/{p} ({scope})");
        }
    }
    if i.dns6 != [0; 16] {
        println!("  DNS6 {}", core::net::Ipv6Addr::from(i.dns6));
    }
    println!("  RX {} packets  TX {} packets", i.rx_packets, i.tx_packets);
    0
}

const PING_USAGE: &str = "ping [-4] [-6] [-c count] [-s bytes] [-t ttl] <host>";

/// `ping [-4] [-6] [-c N] [-s bytes] [-t ttl] <host>`: one echo a second until Ctrl+C (or N),
/// then the statistics. `-4`/`-6` choose the host's IPv4 or IPv6 address (default: the first
/// one). The console is put in raw mode so that Ctrl+C reaches ping instead of ending it.
fn ping(args: &[&str]) -> i64 {
    use core::net::IpAddr;
    let (flags, values, rest) = crate::options(args, "cst");
    let value = |c: char| values.iter().find(|v| v.0 == c).map(|v| v.1);
    let count: Option<u32> = value('c').and_then(|v| v.parse().ok());
    // At most what fits in one packet (no fragments; see docs/user-guide/network.md).
    let size: usize = match value('s').map(str::parse) {
        None => 32,
        Some(Ok(s)) if s <= 1472 => s,
        _ => return usage(PING_USAGE),
    };
    let ttl: Option<u8> = match value('t').map(str::parse) {
        None => None,
        Some(Ok(t)) if t > 0 => Some(t),
        _ => return usage(PING_USAGE),
    };
    let [host] = rest[..] else {
        return usage(PING_USAGE);
    };
    let addrs = match libos::net::resolve_all(host) {
        Ok(a) => a,
        Err(e) => return fail("ping", host, e),
    };
    let want =
        |a: &IpAddr| (!flags.contains('4') || a.is_ipv4()) && (!flags.contains('6') || a.is_ipv6());
    let Some(addr) = addrs.into_iter().find(want) else {
        eprintln!("ping: {host}: no address of that kind");
        return 1;
    };
    println!("PING {host} ({addr})");
    let raw = libos::set_raw(true).is_ok();
    let stop = || {
        if raw && libos::stdio::stdin_pending() > 0 {
            let mut b = [0u8; 16];
            let n = libos::read_stdin(&mut b).unwrap_or(0);
            return b[..n].contains(&0x03);
        }
        false
    };
    let (mut sent, mut got, mut times) = (0u32, 0u32, Vec::new());
    let mut interrupted = false;
    for seq in 1.. {
        sent += 1;
        match libos::sys::ping_with(addr, seq as u16, size, ttl) {
            Ok(t) => {
                got += 1;
                times.push(t.as_micros() as u64);
                println!(
                    "reply from {addr}: seq={seq} time={}.{:03} ms",
                    t.as_micros() / 1000,
                    t.as_micros() % 1000
                );
            }
            Err(Error::TimedOut) => println!("no reply: seq={seq}"),
            Err(e) => {
                eprintln!("ping: {}", crate::message(e));
                break;
            }
        }
        if count.is_some_and(|c| sent >= c) {
            break;
        }
        // A second between echoes, watching for Ctrl+C.
        for _ in 0..10 {
            if stop() {
                interrupted = true;
                break;
            }
            let _ = libos::sleep(Duration::from_millis(100));
        }
        if interrupted || stop() {
            break;
        }
    }
    if raw {
        let _ = libos::set_raw(false);
    }
    let loss = (sent - got) * 100 / sent.max(1);
    println!("--- {host} ping statistics ---");
    println!("{sent} sent, {got} received, {loss}% loss");
    if !times.is_empty() {
        let (min, max) = (times.iter().min().unwrap(), times.iter().max().unwrap());
        let avg = times.iter().sum::<u64>() / times.len() as u64;
        let ms = |us: u64| format!("{}.{:03}", us / 1000, us % 1000);
        println!(
            "round trip min/avg/max = {}/{}/{} ms",
            ms(*min),
            ms(avg),
            ms(*max)
        );
    }
    if got > 0 { 0 } else { 1 }
}

/// Reads from `stream` until `buf` holds a complete header block; returns its length.
fn read_head(stream: &mut TcpStream, buf: &mut Vec<u8>) -> libos::Result<usize> {
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            return Ok(i + 4);
        }
        if buf.len() > 64 << 10 {
            return Err(Error::TooLarge);
        }
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Err(Error::Closed);
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// `httpd [port] [dir]`: serves the files of `dir` (default `/var/www`) on `port` (default 80,
/// root only below 1024), one request at a time, until Ctrl+C.
fn httpd(args: &[&str]) -> i64 {
    let port: u16 = args.first().and_then(|p| p.parse().ok()).unwrap_or(80);
    let dir = args.get(1).copied().unwrap_or("/var/www");
    let listener = match TcpListener::bind(port) {
        Ok(l) => l,
        Err(e) => return fail("httpd", &format!("port {port}"), e),
    };
    println!("httpd: serving {dir} on port {port} (Ctrl+C stops)");
    loop {
        let (mut stream, peer) = match listener.accept() {
            Ok(c) => c,
            Err(e) => return fail("httpd", "accept", e),
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        let mut buf = Vec::new();
        let Ok(n) = read_head(&mut stream, &mut buf) else {
            continue;
        };
        let head = String::from_utf8_lossy(&buf[..n]).into_owned();
        let mut words = head.lines().next().unwrap_or("").split_whitespace();
        let (method, target) = (words.next().unwrap_or(""), words.next().unwrap_or("/"));
        let path = target.split('?').next().unwrap_or("/");
        let (code, reason, body, kind) = if method != "GET" {
            (
                405,
                "Method Not Allowed",
                b"method not allowed\n".to_vec(),
                "text/plain",
            )
        } else if path.split('/').any(|p| p == "..") {
            (403, "Forbidden", b"forbidden\n".to_vec(), "text/plain")
        } else {
            let file = if path.ends_with('/') {
                format!("{dir}{path}index.html")
            } else {
                format!("{dir}{path}")
            };
            match fs::read(&file) {
                Ok(data) => (200, "OK", data, content_type(&file)),
                Err(Error::NotPermitted) => {
                    (403, "Forbidden", b"forbidden\n".to_vec(), "text/plain")
                }
                Err(_) => (404, "Not Found", b"not found\n".to_vec(), "text/plain"),
            }
        };
        let reply = format!(
            "HTTP/1.1 {code} {reason}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\nServer: seOS-httpd/0.8\r\n\r\n",
            body.len()
        );
        let sent = stream
            .write_all(reply.as_bytes())
            .and_then(|()| stream.write_all(&body));
        println!(
            "{peer} {method} {path} {code}{}",
            if sent.is_err() { " (not sent)" } else { "" }
        );
    }
}

fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("txt") => "text/plain; charset=utf-8",
        Some("css") => "text/css",
        Some("js") => "text/javascript",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        _ => "application/octet-stream",
    }
}

/// The connection `nc` moves bytes over.
enum NcSock {
    Tcp(TcpStream),
    /// UDP, and the peer (for `-l`: the first sender).
    Udp(UdpSocket, Option<core::net::SocketAddr>),
}

const NC_USAGE: &str = "nc [-l] [-u] [-v] [-w seconds] [host] port";

/// `nc [-l] [-u] [-v] [-w seconds] [host] port`: stdin to the socket and the socket
/// to stdout, both at once (`poll`). `-l` waits for one connection (or datagram) on `port`;
/// `-u` is UDP; `-w` ends after that long with nothing to move. End of stdin (Ctrl+D on an
/// empty console line) sends the end of data; the peer's end of data ends `nc`.
fn nc(args: &[&str]) -> i64 {
    use libos::poll::{HUP, READ};
    use libos::{PollFd, Source};
    let (flags, values, rest) = crate::options(args, "w");
    let (listen, udp, verbose) = (
        flags.contains('l'),
        flags.contains('u'),
        flags.contains('v'),
    );
    let idle = values
        .iter()
        .find(|v| v.0 == 'w')
        .and_then(|v| v.1.parse().ok())
        .map(Duration::from_secs);
    let (host, port) = match (listen, &rest[..]) {
        (true, [port]) | (true, [_, port]) => (None, *port),
        (false, [host, port]) => (Some(*host), *port),
        _ => return usage(NC_USAGE),
    };
    let Ok(port) = port.parse::<u16>() else {
        return usage(NC_USAGE);
    };
    let mut sock = match (listen, udp, host) {
        (true, false, _) => {
            let l = match TcpListener::bind(port) {
                Ok(l) => l,
                Err(e) => return fail("nc", &format!("port {port}"), e),
            };
            match l.accept() {
                Ok((s, peer)) => {
                    if verbose {
                        eprintln!("nc: connection from {peer}");
                    }
                    NcSock::Tcp(s)
                }
                Err(e) => return fail("nc", "accept", e),
            }
        }
        (true, true, _) => match UdpSocket::bind(port) {
            Ok(u) => NcSock::Udp(u, None),
            Err(e) => return fail("nc", &format!("port {port}"), e),
        },
        (false, false, Some(h)) => match TcpStream::connect_host(h, port, None) {
            Ok(s) => {
                if verbose {
                    eprintln!("nc: connected to {h} port {port}");
                }
                NcSock::Tcp(s)
            }
            Err(e) => return fail("nc", h, e),
        },
        (false, true, Some(h)) => {
            let peer = match libos::net::resolve(h) {
                Ok(ip) => core::net::SocketAddr::new(ip, port),
                Err(e) => return fail("nc", h, e),
            };
            match UdpSocket::bind(0) {
                Ok(u) => NcSock::Udp(u, Some(peer)),
                Err(e) => return fail("nc", "udp", e),
            }
        }
        _ => return usage(NC_USAGE),
    };
    let console = matches!(libos::stdio::fd(0), libos::stdio::Fd::Console);
    let source = match &sock {
        NcSock::Tcp(s) => s.source(),
        NcSock::Udp(u, _) => u.source(),
    };
    let mut stdin_open = true;
    let mut buf = alloc::vec![0u8; 4096];
    loop {
        let mut fds = [
            PollFd::new(source, READ),
            PollFd::new(Source::Stdin, if stdin_open { READ } else { 0 }),
        ];
        let n = if stdin_open { 2 } else { 1 };
        match libos::poll(&mut fds[..n], idle) {
            Ok(0) => return 0, // -w: nothing for that long
            Ok(_) => {}
            Err(e) => return fail("nc", "poll", e),
        }
        if fds[0].ready & (READ | HUP) != 0 {
            let got = match &mut sock {
                NcSock::Tcp(s) => s.read(&mut buf),
                NcSock::Udp(u, peer) => u.recv_from(&mut buf).map(|(k, from)| {
                    peer.get_or_insert(from);
                    k
                }),
            };
            match got {
                Ok(0) if matches!(sock, NcSock::Tcp(_)) => return 0,
                Ok(k) => {
                    if libos::write_stdout(&buf[..k]).is_err() {
                        return 0;
                    }
                }
                Err(Error::Closed) => return 0,
                Err(e) => return fail("nc", "read", e),
            }
        }
        if n == 2 && fds[1].ready & (READ | HUP) != 0 {
            let mut k = match libos::read_stdin(&mut buf[..4095]) {
                Ok(k) => k,
                Err(e) => return fail("nc", "stdin", e),
            };
            // The console gives a line without its newline, and Ctrl+D as a line of 0x04.
            let eof = if console { buf[..k] == [0x04] } else { k == 0 };
            if eof {
                stdin_open = false;
                if let NcSock::Tcp(s) = &sock {
                    let _ = s.shutdown(libos::net::Shutdown::Write);
                }
                continue;
            }
            if console {
                buf[k] = b'\n';
                k += 1;
            }
            let sent = match &mut sock {
                NcSock::Tcp(s) => s.write_all(&buf[..k]),
                NcSock::Udp(u, Some(peer)) => u.send_to(&buf[..k], *peer).map(drop),
                NcSock::Udp(_, None) => Ok(()), // -l -u: nobody to send to yet
            };
            if let Err(e) = sent {
                return fail("nc", "write", e);
            }
        }
    }
}

/// `ss [-t] [-u] [-l] [-a]`: the open sockets: connections by default, `-l`
/// listening ones only, `-a` all; `-t`/`-u` only TCP/UDP.
fn ss(args: &[&str]) -> i64 {
    let (flags, _, _) = crate::options(args, "");
    let mut socks = [abi::SockInfo::default(); 64];
    let n = match libos::net::sockets(&mut socks) {
        Ok(n) => n,
        Err(e) => return fail("ss", "net", e),
    };
    let mut procs = [abi::ProcInfo::default(); 64];
    let np = libos::sys::ps(&mut procs).unwrap_or(0);
    let owner = |client: u16| {
        procs[..np]
            .iter()
            .find(|p| p.index == client as u32)
            .map(|p| {
                let len = p.name.iter().position(|&b| b == 0).unwrap_or(16);
                format!(
                    "{}/{}",
                    p.pid,
                    core::str::from_utf8(&p.name[..len]).unwrap_or("?")
                )
            })
            .unwrap_or_default()
    };
    const STATES: [&str; 11] = [
        "CLOSED",
        "LISTEN",
        "SYN-SENT",
        "SYN-RECV",
        "ESTAB",
        "FIN-WAIT-1",
        "FIN-WAIT-2",
        "CLOSE-WAIT",
        "CLOSING",
        "LAST-ACK",
        "TIME-WAIT",
    ];
    let (tcp_only, udp_only) = (flags.contains('t'), flags.contains('u'));
    println!(
        "{:<6} {:<11} {:<22} {:<22} PROCESS",
        "PROTO", "STATE", "LOCAL", "PEER"
    );
    for s in &socks[..n] {
        let listening = s.kind == abi::sock::LISTEN;
        let shown = if flags.contains('a') {
            true
        } else if flags.contains('l') {
            listening || s.kind == abi::sock::UDP
        } else {
            !listening
        };
        let is_udp = s.kind == abi::sock::UDP;
        if !shown || (tcp_only && is_udp) || (udp_only && !is_udp) {
            continue;
        }
        let addr = |a: abi::SockAddr| {
            if a.family == 0 {
                String::from("*")
            } else {
                libos::net::sock_addr(a).to_string()
            }
        };
        let state = if is_udp {
            "UNCONN"
        } else {
            STATES.get(s.state as usize).copied().unwrap_or("?")
        };
        println!(
            "{:<6} {:<11} {:<22} {:<22} {}",
            if is_udp { "udp" } else { "tcp" },
            state,
            addr(s.local),
            addr(s.remote),
            owner(s.client)
        );
    }
    0
}

const IP_USAGE: &str = "ip addr | ip route | ip link | ip neigh | ip addr add|del <addr>/<prefix> | ip route add|del <net>/<prefix>|default via <gateway>";

fn ip_text(family: u8, raw: &[u8; 16]) -> String {
    if family == 6 {
        core::net::Ipv6Addr::from(*raw).to_string()
    } else {
        Ipv4Addr::new(raw[0], raw[1], raw[2], raw[3]).to_string()
    }
}

/// `ip addr|route|link|neigh` and `ip addr|route add|del` (root for changes; they last
/// until `net` starts again, `/etc/network` keeps settings).
fn ip(args: &[&str]) -> i64 {
    let mut ifs = [abi::IfInfo::default(); 4];
    let n = match libos::sys::interfaces(&mut ifs) {
        Ok(n) => n,
        Err(e) => return fail("ip", "net", e),
    };
    let mac = |m: [u8; 6]| {
        let parts: Vec<String> = m.iter().map(|b| format!("{b:02x}")).collect();
        parts.join(":")
    };
    match args {
        [] | ["a" | "addr" | "address"] | ["a" | "addr" | "address", "show"] => {
            // The loopback addresses are shown as `lo`, as on Linux.
            println!("1: lo: <LOOPBACK,UP>");
            for i in &ifs[..n] {
                for a in i.addrs[..i.naddr as usize]
                    .iter()
                    .filter(|a| a.flags & abi::ifaddr::LOOPBACK != 0)
                {
                    let kind = if a.family == 6 { "inet6" } else { "inet" };
                    println!("    {kind} {}/{}", ip_text(a.family, &a.addr), a.prefix);
                }
            }
            for (k, i) in ifs[..n].iter().enumerate() {
                let name = core::str::from_utf8(&i.name)
                    .unwrap_or("?")
                    .trim_end_matches('\0');
                let state = if i.link == 1 {
                    "UP,LOWER_UP"
                } else {
                    "NO-CARRIER"
                };
                println!("{}: {name}: <{state}> mtu {}", k + 2, i.mtu);
                println!("    link/ether {}", mac(i.mac));
                for a in i.addrs[..i.naddr as usize]
                    .iter()
                    .filter(|a| a.flags & abi::ifaddr::LOOPBACK == 0)
                {
                    let kind = if a.family == 6 { "inet6" } else { "inet" };
                    let how = match a.flags {
                        f if f & abi::ifaddr::DHCP != 0 => "dynamic",
                        f if f & abi::ifaddr::LINK_LOCAL != 0 => "scope link",
                        f if f & abi::ifaddr::SLAAC != 0 => "scope global dynamic",
                        _ => "scope global",
                    };
                    println!(
                        "    {kind} {}/{} {how}",
                        ip_text(a.family, &a.addr),
                        a.prefix
                    );
                }
            }
            0
        }
        ["l" | "link"] | ["l" | "link", "show"] => {
            println!("1: lo: <LOOPBACK,UP> mtu 65536");
            for (k, i) in ifs[..n].iter().enumerate() {
                let name = core::str::from_utf8(&i.name)
                    .unwrap_or("?")
                    .trim_end_matches('\0');
                let state = if i.link == 1 {
                    "UP,LOWER_UP"
                } else {
                    "NO-CARRIER"
                };
                println!("{}: {name}: <{state}> mtu {}", k + 2, i.mtu);
                println!(
                    "    link/ether {}  RX {} packets  TX {} packets",
                    mac(i.mac),
                    i.rx_packets,
                    i.tx_packets
                );
            }
            0
        }
        ["r" | "route"] | ["r" | "route", "show"] | ["-6", "r" | "route"] => {
            let mut routes = [abi::RouteInfo::default(); 16];
            let n = libos::sys::routes(&mut routes).unwrap_or(0);
            let six = args.first() == Some(&"-6");
            for r in routes[..n].iter().filter(|r| (r.family == 6) == six) {
                let dest = if r.prefix == 0 {
                    String::from("default")
                } else {
                    format!("{}/{}", ip_text(r.family, &r.dest), r.prefix)
                };
                if r.flags & 1 != 0 {
                    println!("{dest} via {} dev eth0", ip_text(r.family, &r.gateway));
                } else {
                    println!(
                        "{dest} dev eth0 proto kernel scope link src {}",
                        ip_text(r.family, &r.src)
                    );
                }
            }
            0
        }
        ["n" | "neigh" | "neighbour"] | ["n" | "neigh" | "neighbour", "show"] => {
            let mut neigh = [abi::NeighInfo::default(); 32];
            let n = libos::sys::neighbours(&mut neigh).unwrap_or(0);
            for e in &neigh[..n] {
                println!(
                    "{} dev eth0 lladdr {} ({} s ago)",
                    ip_text(e.family, &e.addr),
                    mac(e.mac),
                    e.age
                );
            }
            0
        }
        ["a" | "addr" | "address", op @ ("add" | "del"), cidr, ..] => {
            let Some((addr, prefix)) = cidr.split_once('/').and_then(|(a, p)| {
                Some((a.parse::<core::net::IpAddr>().ok()?, p.parse::<u8>().ok()?))
            }) else {
                return usage(IP_USAGE);
            };
            match libos::sys::address(*op == "add", addr, prefix) {
                Ok(()) => 0,
                Err(e) => fail("ip", cidr, e),
            }
        }
        ["r" | "route", op @ ("add" | "del"), dest, "via", gw, ..] => {
            let Ok(via) = gw.parse::<core::net::IpAddr>() else {
                return usage(IP_USAGE);
            };
            let parsed = if *dest == "default" {
                let any = if via.is_ipv6() {
                    core::net::IpAddr::V6(core::net::Ipv6Addr::UNSPECIFIED)
                } else {
                    core::net::IpAddr::V4(Ipv4Addr::UNSPECIFIED)
                };
                Some((any, 0))
            } else {
                dest.split_once('/')
                    .and_then(|(a, p)| Some((a.parse().ok()?, p.parse().ok()?)))
            };
            let Some((net, prefix)) = parsed else {
                return usage(IP_USAGE);
            };
            match libos::sys::route(*op == "add", net, prefix, via) {
                Ok(()) => 0,
                Err(e) => fail("ip", dest, e),
            }
        }
        _ => usage(IP_USAGE),
    }
}

/// `hostname [name]`: the machine's name; root renames it now (DHCP, mDNS) and in
/// `/etc/hostname` for the next start.
fn hostname(args: &[&str]) -> i64 {
    match args {
        [] => match libos::sys::hostname() {
            Ok(n) => {
                println!("{n}");
                0
            }
            Err(e) => fail("hostname", "net", e),
        },
        [name] => {
            if let Err(e) = libos::sys::set_hostname(name) {
                return fail("hostname", name, e);
            }
            match fs::File::create("/etc/hostname")
                .and_then(|mut f| f.write_all(format!("{name}\n").as_bytes()))
            {
                Ok(()) => 0,
                Err(e) => fail("hostname", "/etc/hostname", e),
            }
        }
        _ => usage("hostname [name]"),
    }
}
