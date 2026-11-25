//! Network diagnostics: dig, traceroute, capture, netperf.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use core::time::Duration;

use libos::net::{Hop, Shutdown, TcpListener, TcpStream, UdpSocket};
use libos::{Error, eprintln, fs, println};

use crate::{fail, usage};

pub fn run(name: &str, args: &[&str]) -> i64 {
    match name {
        "dig" => dig(args),
        "traceroute" => traceroute(args),
        "capture" => capture(args),
        "netperf" => netperf(args),
        "fw" => fw(args),
        _ => 127,
    }
}

const TYPES: &[(&str, u16)] = &[
    ("A", dns::A),
    ("AAAA", dns::AAAA),
    ("CNAME", dns::CNAME),
    ("MX", dns::MX),
    ("TXT", dns::TXT),
    ("NS", dns::NS),
    ("SOA", dns::SOA),
    ("PTR", dns::PTR),
    ("SRV", dns::SRV),
    ("ANY", dns::ANY),
];

fn type_name(t: u16) -> String {
    TYPES
        .iter()
        .find(|e| e.1 == t)
        .map_or_else(|| format!("TYPE{t}"), |e| String::from(e.0))
}

fn record_text(r: &dns::Record) -> String {
    let data = match &r.data {
        dns::Data::A(a) => Ipv4Addr::from(*a).to_string(),
        dns::Data::Aaaa(a) => Ipv6Addr::from(*a).to_string(),
        dns::Data::Name(n) => format!("{n}."),
        dns::Data::Mx(p, n) => format!("{p} {n}."),
        dns::Data::Txt(parts) => parts
            .iter()
            .map(|p| format!("\"{}\"", String::from_utf8_lossy(p)))
            .collect::<Vec<_>>()
            .join(" "),
        dns::Data::Srv {
            priority,
            weight,
            port,
            target,
        } => format!("{priority} {weight} {port} {target}."),
        dns::Data::Soa {
            mname,
            rname,
            serial,
            minimum,
        } => format!("{mname}. {rname}. {serial} ... {minimum}"),
        dns::Data::Other(d) => format!("\\# {}", d.len()),
    };
    format!("{}.\t{}\tIN\t{}\t{data}", r.name, r.ttl, type_name(r.rtype))
}

const DIG_USAGE: &str = "dig [@server] name [A|AAAA|CNAME|MX|TXT|NS|SOA|PTR|SRV|ANY]";

/// `dig [@server] name [type]`: one question straight to a DNS server (the resolver's
/// first by default), not through `net`'s cache; the answer as `dig` prints it.
fn dig(args: &[&str]) -> i64 {
    let (mut server, mut name, mut qtype) = (None, None, dns::A);
    for a in args {
        if let Some(s) = a.strip_prefix('@') {
            server = Some(s);
        } else if let Some(t) = TYPES.iter().find(|t| t.0.eq_ignore_ascii_case(a)) {
            qtype = t.1;
        } else if name.is_none() {
            name = Some(*a);
        } else {
            return usage(DIG_USAGE);
        }
    }
    let Some(name) = name else {
        return usage(DIG_USAGE);
    };
    let server = match server {
        Some(s) => match libos::net::resolve(s) {
            Ok(ip) => SocketAddr::new(ip, 53),
            Err(e) => return fail("dig", s, e),
        },
        None => match libos::net::dns_servers()
            .ok()
            .and_then(|v| v.first().copied())
        {
            Some(s) => s,
            None => {
                eprintln!("dig: no DNS server (no network yet?)");
                return 1;
            }
        },
    };
    let mut id = [0u8; 2];
    let _ = libos::random(&mut id);
    let id = u16::from_le_bytes(id);
    let Ok(query) = dns::query(id, name, qtype, dns::CLASS_IN, true) else {
        eprintln!("dig: {name}: not a valid name");
        return 1;
    };
    let sock = match UdpSocket::bind(0) {
        Ok(s) => s,
        Err(e) => return fail("dig", "udp", e),
    };
    let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
    let mut buf = vec![0u8; 4096];
    let start = libos::now();
    let mut answer = None;
    'tries: for _ in 0..3 {
        if let Err(e) = sock.send_to(&query, server) {
            return fail("dig", "send", e);
        }
        loop {
            match sock.recv_from(&mut buf) {
                Ok((n, from)) if from == server => {
                    if let Ok(m) = dns::parse(&buf[..n])
                        && m.id == id
                    {
                        answer = Some(m);
                        break 'tries;
                    }
                }
                Ok(_) => {}
                Err(Error::TimedOut) => break,
                Err(e) => return fail("dig", "receive", e),
            }
        }
    }
    let ms = (libos::now() - start).as_millis();
    let Some(m) = answer else {
        println!(";; connection timed out; no servers could be reached ({server})");
        return 9;
    };
    let status = match m.rcode {
        0 => "NOERROR",
        1 => "FORMERR",
        2 => "SERVFAIL",
        3 => "NXDOMAIN",
        5 => "REFUSED",
        _ => "ERROR",
    };
    println!("; <<>> seOS dig <<>> {name} {}", type_name(qtype));
    println!(
        ";; ->>HEADER<<- status: {status}, id: {}{}",
        m.id,
        if m.truncated { ", truncated" } else { "" }
    );
    println!(";; QUESTION SECTION:\n;{name}.\t\tIN\t{}", type_name(qtype));
    for (title, records) in [
        ("ANSWER", &m.answers),
        ("AUTHORITY", &m.authority),
        ("ADDITIONAL", &m.additional),
    ] {
        if !records.is_empty() {
            println!("\n;; {title} SECTION:");
            for r in records.iter() {
                println!("{}", record_text(r));
            }
        }
    }
    println!("\n;; Query time: {ms} msec\n;; SERVER: {}#53", server.ip());
    0
}

const TRACE_USAGE: &str = "traceroute [-4] [-6] [-I] [-m hops] host";

/// `traceroute [-4] [-6] [-I] [-m hops] host`: probes with hop limits 1, 2, ...;
/// UDP to ports from 33434, or ICMP echoes (`-I`); three a hop, `*` when nothing answers.
fn traceroute(args: &[&str]) -> i64 {
    let (flags, values, rest) = crate::options(args, "m");
    let max: u8 = values
        .iter()
        .find(|v| v.0 == 'm')
        .and_then(|v| v.1.parse().ok())
        .unwrap_or(30);
    let [host] = rest[..] else {
        return usage(TRACE_USAGE);
    };
    let addrs = match libos::net::resolve_all(host) {
        Ok(a) => a,
        Err(e) => return fail("traceroute", host, e),
    };
    let want6 = flags.contains('6');
    let Some(ip) = addrs
        .iter()
        .find(|a| a.is_ipv6() == want6)
        .or_else(|| {
            (!flags.contains('4') && !want6)
                .then(|| addrs.first())
                .flatten()
        })
        .copied()
    else {
        eprintln!("traceroute: {host}: no address of that kind");
        return 1;
    };
    let icmp = flags.contains('I');
    println!("traceroute to {host} ({ip}), {max} hops max");
    for ttl in 1..=max {
        let mut line = format!("{ttl:2} ");
        let mut seen: Option<IpAddr> = None;
        let mut done = false;
        for k in 0..3u16 {
            let port = if icmp { 0 } else { 33434 + ttl as u16 * 3 + k };
            match libos::net::trace(SocketAddr::new(ip, port), ttl) {
                Ok((hop, rtt)) => {
                    let (who, end) = match hop {
                        Hop::Router(a) => (a, false),
                        Hop::Reached(a) => (a, true),
                        Hop::Unreachable(a) => (a, true),
                    };
                    if seen != Some(who) {
                        line.push_str(&format!(" {who}"));
                        seen = Some(who);
                    }
                    let us = rtt.as_micros();
                    line.push_str(&format!("  {}.{:03} ms", us / 1000, us % 1000));
                    if matches!(hop, Hop::Unreachable(_)) {
                        line.push_str(" !H");
                    }
                    done |= end;
                }
                Err(Error::TimedOut) => line.push_str(" *"),
                Err(e) => return fail("traceroute", host, e),
            }
        }
        println!("{line}");
        if done {
            return 0;
        }
    }
    0
}

const CAPTURE_USAGE: &str =
    "capture [-c count] [-t seconds] [-w file.pcap] [tcp|udp|icmp|arp] [host <addr>] [port <n>]";

/// `capture [-c count] [-t seconds] [-w file] [filter]` (root): frames in and out of
/// the network card that match, into a pcap file (`tcpdump -r`, Wireshark) or as one line
/// each. Ctrl+C, `-c` or `-t` stops.
fn capture(args: &[&str]) -> i64 {
    let (_, values, rest) = crate::options(args, "ctw");
    let value = |c: char| values.iter().find(|v| v.0 == c).map(|v| v.1);
    let count: Option<u64> = value('c').and_then(|v| v.parse().ok());
    let secs: Option<u64> = value('t').and_then(|v| v.parse().ok());
    let mut filter = abi::CaptureFilter::default();
    let mut words = rest.iter();
    while let Some(&w) = words.next() {
        match w {
            "tcp" => filter.proto = abi::capture::TCP,
            "udp" => filter.proto = abi::capture::UDP,
            "icmp" => filter.proto = abi::capture::ICMP,
            "arp" => filter.proto = abi::capture::ARP,
            "and" => {}
            "port" => match words.next().and_then(|p| p.parse().ok()) {
                Some(p) => filter.port = p,
                None => return usage(CAPTURE_USAGE),
            },
            "host" => match words.next().and_then(|h| libos::net::resolve(h).ok()) {
                Some(ip) => {
                    let mut raw = abi::SockAddr::default();
                    match ip {
                        IpAddr::V4(a) => {
                            raw.family = 4;
                            raw.addr[..4].copy_from_slice(&a.octets());
                        }
                        IpAddr::V6(a) => {
                            raw.family = 6;
                            raw.addr = a.octets();
                        }
                    }
                    filter.host = raw;
                }
                None => return usage(CAPTURE_USAGE),
            },
            _ => return usage(CAPTURE_USAGE),
        }
    }
    let mut file = match value('w') {
        Some(path) => match fs::File::create(path) {
            Ok(mut f) => {
                // pcap: magic, version 2.4, zone 0, accuracy 0, snap length, Ethernet (1).
                let mut header = 0xa1b2_c3d4u32.to_le_bytes().to_vec();
                header.extend_from_slice(&2u16.to_le_bytes());
                header.extend_from_slice(&4u16.to_le_bytes());
                for v in [0u32, 0, 65535, 1] {
                    header.extend_from_slice(&v.to_le_bytes());
                }
                if let Err(e) = f.write_all(&header) {
                    return fail("capture", path, e);
                }
                Some(f)
            }
            Err(e) => return fail("capture", path, e),
        },
        None => None,
    };
    if let Err(e) = libos::net::capture(Some(filter)) {
        return fail("capture", "net", e);
    }
    let raw = libos::set_raw(true).is_ok();
    let start = libos::now();
    let mut buf = vec![0u8; abi::SHM_NET_SIZE];
    let mut got = 0u64;
    let result = 'read: loop {
        if raw && libos::stdio::stdin_pending() > 0 {
            let mut b = [0u8; 16];
            let n = libos::read_stdin(&mut b).unwrap_or(0);
            if b[..n].contains(&0x03) {
                break Ok(());
            }
        }
        if count.is_some_and(|c| got >= c)
            || secs.is_some_and(|s| libos::now() - start >= Duration::from_secs(s))
        {
            break Ok(());
        }
        let n = match libos::net::capture_read(&mut buf, Duration::from_millis(500)) {
            Ok(n) => n,
            Err(e) => break Err(e),
        };
        let mut at = 0;
        while at + 16 <= n && count.is_none_or(|c| got < c) {
            let len = u32::from_le_bytes(buf[at + 8..at + 12].try_into().unwrap()) as usize;
            let record = &buf[at..at + 16 + len];
            match &mut file {
                Some(f) => {
                    if let Err(e) = f.write_all(record) {
                        break 'read Err(e);
                    }
                }
                None => println!("{}", summary(record)),
            }
            got += 1;
            at += 16 + len;
        }
    };
    let _ = libos::net::capture(None);
    if raw {
        let _ = libos::set_raw(false);
    }
    if let Err(e) = result {
        return fail("capture", "net", e);
    }
    eprintln!("capture: {got} packets");
    0
}

/// One line for a pcap record: time, then what the frame is.
fn summary(record: &[u8]) -> String {
    let usec = u32::from_le_bytes(record[4..8].try_into().unwrap());
    let secs = u32::from_le_bytes(record[..4].try_into().unwrap());
    let (_, _, _, h, m, s) = crate::civil(secs as u64);
    let f = &record[16..];
    let time = format!("{h:02}:{m:02}:{s:02}.{usec:06}");
    if f.len() < 14 {
        return format!("{time} short frame");
    }
    let what = match u16::from_be_bytes([f[12], f[13]]) {
        0x0806 if f.len() >= 42 => {
            let ip = |o: usize| Ipv4Addr::new(f[o], f[o + 1], f[o + 2], f[o + 3]);
            if f[21] == 1 {
                format!("ARP who-has {} tell {}", ip(38), ip(28))
            } else {
                format!("ARP {} is-at {:02x?}", ip(28), &f[22..28])
            }
        }
        0x0800 if f.len() >= 34 => {
            let ihl = (f[14] & 15) as usize * 4;
            let src = IpAddr::V4(Ipv4Addr::new(f[26], f[27], f[28], f[29]));
            let dst = IpAddr::V4(Ipv4Addr::new(f[30], f[31], f[32], f[33]));
            transport(f[23], src, dst, f.get(14 + ihl..).unwrap_or(&[]))
        }
        0x86dd if f.len() >= 54 => {
            let src = IpAddr::V6(Ipv6Addr::from(<[u8; 16]>::try_from(&f[22..38]).unwrap()));
            let dst = IpAddr::V6(Ipv6Addr::from(<[u8; 16]>::try_from(&f[38..54]).unwrap()));
            transport(f[20], src, dst, &f[54..])
        }
        t => format!("ethertype {t:#06x}"),
    };
    format!("{time} {what}, length {}", f.len())
}

fn transport(proto: u8, src: IpAddr, dst: IpAddr, p: &[u8]) -> String {
    let port = |o: usize| {
        p.get(o..o + 2)
            .map_or(0, |b| u16::from_be_bytes([b[0], b[1]]))
    };
    match proto {
        6 => {
            let flags = p.get(13).copied().unwrap_or(0);
            let names: String = [(2, 'S'), (16, '.'), (1, 'F'), (4, 'R'), (8, 'P')]
                .iter()
                .filter(|(b, _)| flags & b != 0)
                .map(|(_, c)| *c)
                .collect();
            format!("TCP {src}.{} > {dst}.{} [{names}]", port(0), port(2))
        }
        17 => format!("UDP {src}.{} > {dst}.{}", port(0), port(2)),
        1 | 58 => format!(
            "ICMP{} {src} > {dst} type {}",
            if proto == 58 { "6" } else { "" },
            p.first().copied().unwrap_or(0)
        ),
        n => format!("IP proto {n} {src} > {dst}"),
    }
}

const NETPERF_USAGE: &str =
    "netperf -s [-u] [-p port] | netperf -c host [-u] [-p port] [-t seconds] [-b Mbit/s]";

/// `netperf`: `-s` serves (port 5001), `-c host` measures for `-t` seconds (10).
/// TCP: the client sends `NETPERF tcp`, then data until the time is up, then the end of data;
/// the server answers `RESULT <bytes> <us>`. UDP (`-u`): numbered datagrams at `-b` Mbit/s
/// (10), then an end marker; the server answers how many came, how many were lost, and the
/// jitter (RFC 3550).
fn netperf(args: &[&str]) -> i64 {
    let (flags, values, rest) = crate::options(args, "cptb");
    let value = |c: char| values.iter().find(|v| v.0 == c).map(|v| v.1);
    let port: u16 = value('p').and_then(|p| p.parse().ok()).unwrap_or(5001);
    let secs: u64 = value('t').and_then(|t| t.parse().ok()).unwrap_or(10);
    let udp = flags.contains('u');
    if flags.contains('s') && rest.is_empty() {
        return if udp {
            udp_server(port)
        } else {
            tcp_server(port)
        };
    }
    let Some(host) = value('c') else {
        return usage(NETPERF_USAGE);
    };
    let ip = match libos::net::resolve(host) {
        Ok(ip) => ip,
        Err(e) => return fail("netperf", host, e),
    };
    let to = SocketAddr::new(ip, port);
    if udp {
        let mbit: u64 = value('b').and_then(|b| b.parse().ok()).unwrap_or(10);
        udp_client(to, secs, mbit)
    } else {
        tcp_client(to, secs)
    }
}

fn mbit(bytes: u64, us: u64) -> String {
    let m = bytes * 8 * 100 / us.max(1); // in hundredths of Mbit/s
    format!("{}.{:02} Mbit/s", m / 100, m % 100)
}

fn tcp_client(to: SocketAddr, secs: u64) -> i64 {
    let mut s = match TcpStream::connect(to, None) {
        Ok(s) => s,
        Err(e) => return fail("netperf", "connect", e),
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    if let Err(e) = s.write_all(format!("NETPERF tcp {secs}\n").as_bytes()) {
        return fail("netperf", "send", e);
    }
    let chunk = vec![0x6eu8; 8192];
    let (start, mut sent) = (libos::now(), 0u64);
    while libos::now() - start < Duration::from_secs(secs) {
        match s.write(&chunk) {
            Ok(n) => sent += n as u64,
            Err(e) => return fail("netperf", "send", e),
        }
    }
    let us = (libos::now() - start).as_micros() as u64;
    let _ = s.shutdown(Shutdown::Write);
    let mut reply = Vec::new();
    let mut buf = [0u8; 256];
    while let Ok(n) = s.read(&mut buf) {
        if n == 0 {
            break;
        }
        reply.extend_from_slice(&buf[..n]);
    }
    println!(
        "netperf: TCP to {to}: sent {sent} bytes in {us} us, {}",
        mbit(sent, us)
    );
    let text = String::from_utf8_lossy(&reply);
    let mut words = text.split_whitespace();
    if words.next() == Some("RESULT")
        && let (Some(b), Some(t)) = (
            words.next().and_then(|b| b.parse::<u64>().ok()),
            words.next().and_then(|t| t.parse::<u64>().ok()),
        )
    {
        println!(
            "netperf: the server received {b} bytes in {t} us, {}",
            mbit(b, t)
        );
        0
    } else {
        eprintln!("netperf: no result from the server");
        1
    }
}

fn tcp_server(port: u16) -> i64 {
    let l = match TcpListener::bind(port) {
        Ok(l) => l,
        Err(e) => return fail("netperf", &format!("port {port}"), e),
    };
    println!("netperf: TCP server on port {port} (Ctrl+C stops)");
    loop {
        let Ok((mut s, peer)) = l.accept() else {
            return 1;
        };
        let mut buf = vec![0u8; 8192];
        let (mut got, mut header, mut start) = (0u64, true, libos::now());
        loop {
            match s.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) if header => {
                    // The first line is the header; what follows it is data.
                    header = false;
                    start = libos::now();
                    let line = buf[..n]
                        .iter()
                        .position(|&b| b == b'\n')
                        .map_or(n, |i| i + 1);
                    got += (n - line) as u64;
                }
                Ok(n) => got += n as u64,
            }
        }
        let us = (libos::now() - start).as_micros() as u64;
        let _ = s.write_all(format!("RESULT {got} {us}\n").as_bytes());
        println!("netperf: {peer}: {got} bytes in {us} us, {}", mbit(got, us));
    }
}

/// A datagram: sequence number (`u32::MAX`: the end), the sender's time (µs), padding.
const DATAGRAM: usize = 1400;

fn udp_client(to: SocketAddr, secs: u64, rate: u64) -> i64 {
    let sock = match UdpSocket::bind(0) {
        Ok(s) => s,
        Err(e) => return fail("netperf", "udp", e),
    };
    let mut d = vec![0u8; DATAGRAM];
    // Sent in bursts every 10 ms, so the rate holds without a timer per datagram.
    let per_burst = (rate * 1_000_000 / 8 / 100 / DATAGRAM as u64).max(1);
    let (start, mut seq) = (libos::now(), 0u32);
    while libos::now() - start < Duration::from_secs(secs) {
        for _ in 0..per_burst {
            d[..4].copy_from_slice(&seq.to_le_bytes());
            d[4..12].copy_from_slice(&(libos::now().as_micros() as u64).to_le_bytes());
            if sock.send_to(&d, to).is_ok() {
                seq += 1;
            }
        }
        let _ = libos::sleep(Duration::from_millis(10));
    }
    let us = (libos::now() - start).as_micros() as u64;
    let _ = sock.set_read_timeout(Some(Duration::from_secs(1)));
    let mut buf = [0u8; 64];
    for _ in 0..5 {
        d[..4].copy_from_slice(&u32::MAX.to_le_bytes());
        let _ = sock.send_to(&d[..12], to);
        if let Ok((n, _)) = sock.recv_from(&mut buf)
            && n >= 24
        {
            let field = |i: usize| u64::from_le_bytes(buf[i * 8..i * 8 + 8].try_into().unwrap());
            let (got, lost, jitter) = (field(0), field(1), field(2));
            println!(
                "netperf: UDP to {to}: sent {seq} datagrams in {us} us, {}",
                mbit(seq as u64 * DATAGRAM as u64, us)
            );
            println!(
                "netperf: the server received {got}, lost {lost} ({}%), jitter {}.{:03} ms",
                lost * 100 / (got + lost).max(1),
                jitter / 1000,
                jitter % 1000
            );
            return 0;
        }
    }
    eprintln!("netperf: no result from the server");
    1
}

fn udp_server(port: u16) -> i64 {
    let sock = match UdpSocket::bind(port) {
        Ok(s) => s,
        Err(e) => return fail("netperf", &format!("port {port}"), e),
    };
    println!("netperf: UDP server on port {port} (Ctrl+C stops)");
    let mut buf = vec![0u8; 2048];
    let (mut got, mut top, mut jitter, mut last) = (0u64, 0u64, 0i64, None::<i64>);
    loop {
        let Ok((n, from)) = sock.recv_from(&mut buf) else {
            return 1;
        };
        if n < 12 {
            continue;
        }
        let seq = u32::from_le_bytes(buf[..4].try_into().unwrap());
        if seq == u32::MAX {
            let lost = top.saturating_sub(got);
            let mut r = Vec::new();
            for v in [got, lost, jitter as u64] {
                r.extend_from_slice(&v.to_le_bytes());
            }
            let _ = sock.send_to(&r, from);
            if got > 0 {
                println!("netperf: {from}: {got} datagrams, {lost} lost, jitter {jitter} us");
            }
            (got, top, jitter, last) = (0, 0, 0, None);
            continue;
        }
        // RFC 3550: J += (|D| - J) / 16, D the change in transit time between datagrams.
        let sent = u64::from_le_bytes(buf[4..12].try_into().unwrap()) as i64;
        let transit = libos::now().as_micros() as i64 - sent;
        if let Some(prev) = last {
            jitter += ((transit - prev).abs() - jitter) / 16;
        }
        last = Some(transit);
        got += 1;
        top = top.max(seq as u64 + 1);
    }
}

const FW_USAGE: &str = "fw list | fw reload | fw allow|deny in|out tcp|udp|icmp|any [port N] [from|to addr[/prefix]] [uid N] | fw plugin load [--fail closed] plugin.wasm [config] | fw plugin unload | fw plugin list";
const FW_FILE: &str = "/etc/firewall";

/// `fw` (root): the packet filter's rules in force (`list`), `/etc/firewall` loaded
/// again (`reload`), or a rule added at its end and loaded (`allow`, `deny`). The file is
/// checked here first, so a mistake is reported with its line and the rules in force stay.
fn fw(args: &[&str]) -> i64 {
    match args {
        ["list"] => match libos::net::fw_list() {
            Ok(text) => {
                libos::print!("{text}");
                0
            }
            Err(e) => fail("fw", "list", e),
        },
        ["reload"] => fw_reload(),
        // ADR-44: a packet-filter plugin.
        ["plugin", "load", rest @ ..] if !rest.is_empty() => fw_plugin_load(rest),
        ["plugin", "unload"] => match libos::net::filter_detach() {
            Ok(()) => 0,
            Err(Error::NotFound) => {
                eprintln!("fw: no plugin is loaded");
                1
            }
            Err(e) => fail("fw", "plugin unload", e),
        },
        ["plugin", "list"] => match libos::net::filter_status() {
            Ok(text) => {
                libos::print!("{text}");
                0
            }
            Err(Error::NotFound) => {
                println!("no plugin is loaded");
                0
            }
            Err(e) => fail("fw", "plugin list", e),
        },
        [action @ ("allow" | "deny"), rule @ ..] if !rule.is_empty() => {
            let rule = match firewall::parse_rule(*action == "allow", &rule.join(" ")) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("fw: {e}");
                    return usage(FW_USAGE);
                }
            };
            let mut text = fs::read_to_string(FW_FILE).unwrap_or_default();
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&format!("{rule}\n"));
            if let Err(e) = fs::write(FW_FILE, text.as_bytes()) {
                return fail("fw", FW_FILE, e);
            }
            fw_reload()
        }
        _ => usage(FW_USAGE),
    }
}

/// Where a plugin's host writes what it says (`seos.log`, its errors).
const PLUGIN_LOG: &str = "/var/log/fw-plugin.log";

/// `fw plugin load [--fail closed] plugin.wasm [config]`: starts the plugin's host, on `/bin/aot`
/// when a signed `plugin.aot` is beside it (ADR-42), else on `/bin/wasm`, and waits until it is
/// attached to `net` (or says why not, from its log).
fn fw_plugin_load(args: &[&str]) -> i64 {
    let path = match args {
        ["--fail", "open" | "closed", path, ..] | [path, ..] => *path,
        _ => return usage(FW_USAGE),
    };
    let aot = path
        .strip_suffix(".wasm")
        .is_some_and(|stem| fs::metadata(&format!("{stem}.aot")).is_ok());
    let host = if aot { "/bin/aot" } else { "/bin/wasm" };
    let log = match fs::File::create(PLUGIN_LOG) {
        Ok(f) => f,
        Err(e) => return fail("fw", PLUGIN_LOG, e),
    };
    let pid = match libos::Command::new(host)
        .arg("--netfilter")
        .args(args)
        .stdout(libos::Stdio::Handle(log.handle()))
        .stderr(libos::Stdio::Handle(log.handle()))
        .focus(false)
        .spawn()
    {
        Ok(pid) => pid,
        Err(e) => return fail("fw", host, e),
    };
    drop(log);
    for _ in 0..50 {
        if libos::net::filter_status().is_ok_and(|s| s.starts_with(&format!("plugin: pid {pid},")))
        {
            println!("fw: plugin {path} attached (pid {pid}, {})", &host[5..]);
            return 0;
        }
        let mut procs = [abi::ProcInfo::default(); 64];
        let n = libos::sys::ps(&mut procs).unwrap_or(0);
        if !procs[..n].iter().any(|p| p.pid == pid) {
            break;
        }
        let _ = libos::sleep(Duration::from_millis(100));
    }
    eprintln!("fw: plugin {path} did not attach; its log ({PLUGIN_LOG}):");
    eprintln!(
        "{}",
        fs::read_to_string(PLUGIN_LOG)
            .unwrap_or_default()
            .trim_end()
    );
    1
}

fn fw_reload() -> i64 {
    let text = match fs::read_to_string(FW_FILE) {
        Ok(t) => t,
        Err(e) => return fail("fw", FW_FILE, e),
    };
    if let Err(e) = firewall::parse(&text) {
        eprintln!("fw: {FW_FILE}: {e}; the rules in force stay");
        return 1;
    }
    match libos::net::fw_load(&text) {
        Ok(n) => {
            println!("fw: {n} rules loaded");
            0
        }
        Err(e) => fail("fw", "reload", e),
    }
}
