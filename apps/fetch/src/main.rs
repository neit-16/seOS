//! `fetch`: downloads a URL over HTTP or HTTPS. Its own program, not a
//! command of `core`: TLS makes it about 800 KB (a program with TLS may be up to
//! 1 MB, as a server).
#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::time::Duration;

use libos::net::TcpStream;
use libos::{Error, eprintln, fs};

libos::entry!(main);

const USAGE: &str = "fetch [-v] [--cacert file.pem] [-o file] <url>";

fn main(args: libos::Args) -> i64 {
    let args: Vec<&str> = args.iter().skip(1).collect();
    if args.contains(&"--help") {
        eprintln!("usage: {USAGE}");
        eprintln!(
            "Downloads a URL (http:// or https://): the body to stdout or the file, the status"
        );
        eprintln!(
            "to stderr. --cacert also trusts the CA certificates in that PEM file; -v prints"
        );
        eprintln!("the time to connect (TLS handshake included) and the download speed.");
        return 0;
    }
    fetch(args)
}

fn usage() -> i64 {
    eprintln!("usage: {USAGE}");
    2
}

fn fail(what: &str, e: Error) -> i64 {
    let reason = match e {
        Error::NotFound => "not found",
        Error::NotPermitted => "permission denied",
        Error::NoSpace => "disk full",
        Error::TimedOut => "timed out",
        Error::Refused => "connection refused",
        Error::Closed => "connection closed",
        Error::TooLarge => "too large",
        _ => "failed",
    };
    eprintln!("fetch: {what}: {reason}");
    1
}

/// Buffered standard output, written in pieces of up to 16 KiB.
struct Out {
    buf: Vec<u8>,
}

impl Out {
    fn write(&mut self, data: &[u8]) -> libos::Result<()> {
        if self.buf.len() + data.len() > 16 << 10 {
            self.flush()?;
        }
        if data.len() > 16 << 10 {
            return libos::write_stdout(data).map(drop);
        }
        self.buf.extend_from_slice(data);
        Ok(())
    }

    fn flush(&mut self) -> libos::Result<()> {
        let r = libos::write_stdout(&self.buf).map(drop);
        self.buf.clear();
        r
    }
}

/// `http[s]://host[:port]/path`: (https, host, port, path).
fn parse_url(url: &str) -> Result<(bool, String, u16, String), &'static str> {
    let (https, rest) = match (url.strip_prefix("https://"), url.strip_prefix("http://")) {
        (Some(rest), _) => (true, rest),
        (None, Some(rest)) => (false, rest),
        _ => return Err("only http:// and https:// URLs are supported"),
    };
    let (host_port, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let default = if https { 443 } else { 80 };
    // `[v6 address]` or `[v6 address]:port`, else `host` or `host:port`.
    let (host, port) = if let Some(rest) = host_port.strip_prefix('[') {
        let (h, after) = rest.split_once(']').ok_or("bad IPv6 address")?;
        match after.strip_prefix(':') {
            Some(p) => (h, p.parse().map_err(|_| "bad port")?),
            None if after.is_empty() => (h, default),
            None => return Err("bad IPv6 address"),
        }
    } else {
        match host_port.rsplit_once(':') {
            Some((h, p)) => (h, p.parse().map_err(|_| "bad port")?),
            None => (host_port, default),
        }
    };
    if host.is_empty() {
        return Err("no host");
    }
    Ok((https, host.into(), port, path.into()))
}

/// A connection to a web server, plain or TLS.
#[allow(clippy::large_enum_variant)] // one per fetch
enum Conn {
    Plain(TcpStream),
    Tls(tls::TlsStream),
}

impl Conn {
    fn peer_addr(&self) -> tls::Result<core::net::SocketAddr> {
        match self {
            Conn::Plain(s) => Ok(s.peer_addr()?),
            Conn::Tls(s) => s.peer_addr(),
        }
    }

    fn read(&mut self, buf: &mut [u8]) -> tls::Result<usize> {
        match self {
            Conn::Plain(s) => Ok(s.read(buf)?),
            Conn::Tls(s) => s.read(buf),
        }
    }

    fn write_all(&mut self, buf: &[u8]) -> tls::Result<()> {
        match self {
            Conn::Plain(s) => Ok(s.write_all(buf)?),
            Conn::Tls(s) => s.write_all(buf),
        }
    }
}

fn connect(https: bool, host: &str, port: u16, roots: &[tls::Certificate]) -> tls::Result<Conn> {
    if https {
        return Ok(Conn::Tls(tls::TlsStream::connect(host, port, roots, None)?));
    }
    let stream = TcpStream::connect_host(host, port, None)?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    Ok(Conn::Plain(stream))
}

fn report(host: &str, e: tls::Error) -> i64 {
    match e {
        tls::Error::Net(e) => fail(host, e),
        e => {
            eprintln!("fetch: {host}: {e}");
            1
        }
    }
}

/// Reads from `stream` until `buf` holds a complete header block; returns its length.
fn read_head(stream: &mut Conn, buf: &mut Vec<u8>) -> tls::Result<usize> {
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            return Ok(i + 4);
        }
        if buf.len() > 64 << 10 {
            return Err(Error::TooLarge.into());
        }
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Err(Error::Closed.into());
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
            Sink::Out(o) => o.write(data),
            Sink::File(f) => f.write_all(data),
        }
    }
}

/// `fetch [--cacert file.pem] [-o file] <url>`: HTTP/1.1 GET over TCP or TLS; follows up to 5
/// redirects; the status goes to stderr, the body to stdout or the file. `--cacert`: trust the
/// CA certificates in that file too.
fn fetch(mut args: Vec<&str>) -> i64 {
    let verbose = args
        .iter()
        .position(|&a| a == "-v")
        .map(|i| args.remove(i))
        .is_some();
    let mut roots = Vec::new();
    if let Some(i) = args.iter().position(|&a| a == "--cacert") {
        let Some(&file) = args.get(i + 1) else {
            return usage();
        };
        let pem = match fs::read(file) {
            Ok(p) => p,
            Err(e) => return fail(file, e),
        };
        roots = match tls::certificates(&pem) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("fetch: {file}: {e}");
                return 1;
            }
        };
        args.drain(i..i + 2);
    }
    let out = match args.iter().position(|&a| a == "-o") {
        Some(i) if i + 1 < args.len() => Some(args.drain(i..i + 2).nth(1).unwrap()),
        Some(_) => return usage(),
        None => None,
    };
    let [url] = args[..] else {
        return usage();
    };
    let mut url = url.to_string();
    for _ in 0..=5 {
        let (https, host, port, path) = match parse_url(&url) {
            Ok(u) => u,
            Err(e) => {
                eprintln!("fetch: {url}: {e}");
                return 1;
            }
        };
        let start = libos::now();
        let mut stream = match connect(https, &host, port, &roots) {
            Ok(s) => s,
            Err(e) => return report(&host, e),
        };
        if verbose {
            let us = (libos::now() - start).as_micros();
            let peer = stream
                .peer_addr()
                .map(|a| a.to_string())
                .unwrap_or_default();
            eprintln!("fetch: connected to {host}:{port} ({peer}) in {us} us");
        }
        // An IPv6 address goes in brackets, in `Host` and in URLs.
        let name = if host.contains(':') {
            format!("[{host}]")
        } else {
            host.clone()
        };
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {name}\r\nUser-Agent: seOS-fetch/0.13\r\nAccept: */*\r\nConnection: close\r\n\r\n"
        );
        if let Err(e) = stream.write_all(request.as_bytes()) {
            return report(&host, e);
        }
        let mut buf = Vec::new();
        let head_len = match read_head(&mut stream, &mut buf) {
            Ok(n) => n,
            Err(e) => return report(&host, e),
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
                let scheme = if https { "https" } else { "http" };
                format!("{scheme}://{name}:{port}{location}")
            } else {
                location.into()
            };
            continue;
        }
        let mut sink = match out {
            Some(path) => match fs::File::create(path) {
                Ok(f) => Sink::File(f),
                Err(e) => return fail(path, e),
            },
            None => Sink::Out(Out { buf: Vec::new() }),
        };
        let chunked =
            header(&head, "transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked"));
        let body = buf.split_off(head_len);
        let start = libos::now();
        let result = if chunked {
            copy_chunked(&mut stream, body, &mut sink)
        } else {
            let length = header(&head, "content-length").and_then(|l| l.parse().ok());
            copy_body(&mut stream, body, &mut sink, length)
        };
        if let Sink::Out(o) = &mut sink {
            let _ = o.flush();
        }
        return match result {
            Ok(n) => {
                eprintln!("fetch: {} ({n} bytes)", status_line.trim());
                if verbose {
                    let us = (libos::now() - start).as_micros().max(1) as u64;
                    eprintln!("fetch: body in {us} us, {} MB/s", n / us);
                }
                if (200..300).contains(&code) { 0 } else { 1 }
            }
            Err(e) => report(&host, e),
        };
    }
    eprintln!("fetch: more than 5 redirects");
    1
}

/// The body until the server closes the connection, or `length` bytes (`Content-Length`):
/// fewer is an error (a connection cut short).
fn copy_body(
    stream: &mut Conn,
    first: Vec<u8>,
    sink: &mut Sink,
    length: Option<u64>,
) -> tls::Result<u64> {
    sink.write(&first)?;
    let mut total = first.len() as u64;
    let mut buf = alloc::vec![0u8; abi::SHM_NET_SIZE];
    loop {
        if length.is_some_and(|l| total >= l) {
            return Ok(total);
        }
        let n = stream.read(&mut buf)?;
        if n == 0 {
            return match length {
                Some(_) => Err(Error::Closed.into()),
                None => Ok(total),
            };
        }
        sink.write(&buf[..n])?;
        total += n as u64;
    }
}

/// `Transfer-Encoding: chunked`: hex size line, data, CRLF, until a chunk of size 0.
fn copy_chunked(stream: &mut Conn, mut pending: Vec<u8>, sink: &mut Sink) -> tls::Result<u64> {
    let mut buf = alloc::vec![0u8; abi::SHM_NET_SIZE];
    let mut total = 0;
    let mut fill = |pending: &mut Vec<u8>, stream: &mut Conn| -> tls::Result<()> {
        let n = stream.read(&mut buf)?;
        if n == 0 {
            return Err(Error::Closed.into());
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
