//! Network commands: ifconfig, ping, httpd (`fetch` is its own program).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::net::Ipv4Addr;
use core::time::Duration;

use libos::net::{TcpListener, TcpStream};
use libos::{Error, eprintln, fs, println};

use crate::{fail, usage};

pub fn run(name: &str, args: &[&str]) -> i64 {
    match name {
        "ifconfig" => ifconfig(),
        "ping" => ping(args),
        "httpd" => httpd(args),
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
    println!("  RX {} packets  TX {} packets", i.rx_packets, i.tx_packets);
    0
}

/// `ping [-c N] <host>`: one echo a second until Ctrl+C (or N), then the statistics. The
/// console is put in raw mode so that Ctrl+C reaches ping instead of ending it.
fn ping(args: &[&str]) -> i64 {
    let (_, values, rest) = crate::options(args, "c");
    let count: Option<u32> = values
        .iter()
        .find(|v| v.0 == 'c')
        .and_then(|v| v.1.parse().ok());
    let [host] = rest[..] else {
        return usage("ping [-c count] <host>");
    };
    let addr = match libos::net::resolve(host) {
        Ok(a) => a,
        Err(e) => return fail("ping", host, e),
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
        match libos::sys::ping(addr, seq as u16) {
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
