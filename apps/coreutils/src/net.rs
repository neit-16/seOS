//! Network commands: ifconfig, ping, fetch, httpd.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::net::{Ipv4Addr, SocketAddrV4};
use core::time::Duration;

use libos::net::{TcpListener, TcpStream};
use libos::{Error, eprintln, fs, println};

use crate::{Out, fail, usage};

pub fn run(name: &str, args: &[&str]) -> i64 {
    match name {
        "ifconfig" => ifconfig(),
        "ping" => ping(args),
        "fetch" => fetch(args),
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

/// `http://host[:port]/path`.
fn parse_url(url: &str) -> Result<(String, u16, String), &'static str> {
    if url.starts_with("https://") {
        return Err("HTTPS is not supported yet (only http://)");
    }
    let rest = url
        .strip_prefix("http://")
        .ok_or("only http:// URLs are supported")?;
    let (host_port, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) => (h, p.parse().map_err(|_| "bad port")?),
        None => (host_port, 80),
    };
    if host.is_empty() {
        return Err("no host");
    }
    Ok((host.into(), port, path.into()))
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

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().skip(1).find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

/// Where the body goes: stdout, or a file (`-o`).
enum Sink {
    Out(Out),
    File(fs::File),
}

impl Sink {
    fn write(&mut self, data: &[u8]) -> libos::Result<()> {
        match self {
            Sink::Out(o) => {
                if o.write(data) {
                    Ok(())
                } else {
                    Err(Error::Closed)
                }
            }
            Sink::File(f) => f.write_all(data),
        }
    }
}

/// `fetch [-o file] <url>`: HTTP/1.1 GET; follows up to 5 redirects; the status goes to
/// stderr, the body to stdout or the file.
fn fetch(args: &[&str]) -> i64 {
    let (_, values, rest) = crate::options(args, "o");
    let out = values.iter().find(|v| v.0 == 'o').map(|v| v.1);
    let [url] = rest[..] else {
        return usage("fetch [-o file] <url>");
    };
    let mut url = url.to_string();
    for _ in 0..=5 {
        let (host, port, path) = match parse_url(&url) {
            Ok(u) => u,
            Err(e) => {
                eprintln!("fetch: {url}: {e}");
                return 1;
            }
        };
        let addr = match libos::net::resolve(&host) {
            Ok(a) => a,
            Err(e) => return fail("fetch", &host, e),
        };
        let mut stream = match TcpStream::connect(SocketAddrV4::new(addr, port), None) {
            Ok(s) => s,
            Err(e) => return fail("fetch", &host, e),
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: seOS-fetch/0.8\r\nAccept: */*\r\nConnection: close\r\n\r\n"
        );
        if let Err(e) = stream.write_all(request.as_bytes()) {
            return fail("fetch", &host, e);
        }
        let mut buf = Vec::new();
        let head_len = match read_head(&mut stream, &mut buf) {
            Ok(n) => n,
            Err(e) => return fail("fetch", &host, e),
        };
        let head = String::from_utf8_lossy(&buf[..head_len]).into_owned();
        let status_line = head.lines().next().unwrap_or("");
        let code: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .unwrap_or(0);
        if matches!(code, 301 | 302 | 303 | 307 | 308)
            && let Some(location) = header(&head, "location")
        {
            eprintln!("fetch: {code} -> {location}");
            url = if location.starts_with('/') {
                format!("http://{host}:{port}{location}")
            } else {
                location.into()
            };
            continue;
        }
        let mut sink = match out {
            Some(path) => match fs::File::create(path) {
                Ok(f) => Sink::File(f),
                Err(e) => return fail("fetch", path, e),
            },
            None => Sink::Out(Out::new()),
        };
        let chunked =
            header(&head, "transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked"));
        let body = buf.split_off(head_len);
        let result = if chunked {
            copy_chunked(&mut stream, body, &mut sink)
        } else {
            copy_body(&mut stream, body, &mut sink)
        };
        if let Sink::Out(o) = &mut sink {
            o.flush();
        }
        return match result {
            Ok(n) => {
                eprintln!("fetch: {} ({n} bytes)", status_line.trim());
                if (200..300).contains(&code) { 0 } else { 1 }
            }
            Err(e) => fail("fetch", &host, e),
        };
    }
    eprintln!("fetch: more than 5 redirects");
    1
}

/// The body until the server closes the connection.
fn copy_body(stream: &mut TcpStream, first: Vec<u8>, sink: &mut Sink) -> libos::Result<u64> {
    sink.write(&first)?;
    let mut total = first.len() as u64;
    let mut buf = alloc::vec![0u8; abi::SHM_NET_SIZE];
    loop {
        let n = stream.read(&mut buf)?;
        if n == 0 {
            return Ok(total);
        }
        sink.write(&buf[..n])?;
        total += n as u64;
    }
}

/// `Transfer-Encoding: chunked`: hex size line, data, CRLF, until a chunk of size 0.
fn copy_chunked(
    stream: &mut TcpStream,
    mut pending: Vec<u8>,
    sink: &mut Sink,
) -> libos::Result<u64> {
    let mut buf = alloc::vec![0u8; abi::SHM_NET_SIZE];
    let mut total = 0;
    let mut fill = |pending: &mut Vec<u8>, stream: &mut TcpStream| -> libos::Result<()> {
        let n = stream.read(&mut buf)?;
        if n == 0 {
            return Err(Error::Closed);
        }
        pending.extend_from_slice(&buf[..n]);
        Ok(())
    };
    loop {
        let line_end = loop {
            match pending.windows(2).position(|w| w == b"\r\n") {
                Some(i) => break i,
                None => fill(&mut pending, stream)?,
            }
        };
        let line = core::str::from_utf8(&pending[..line_end]).map_err(|_| Error::BadRequest)?;
        let size = usize::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| Error::BadRequest)?;
        pending.drain(..line_end + 2);
        if size == 0 {
            return Ok(total);
        }
        while pending.len() < size + 2 {
            fill(&mut pending, stream)?;
        }
        sink.write(&pending[..size])?;
        total += size as u64;
        pending.drain(..size + 2);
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
