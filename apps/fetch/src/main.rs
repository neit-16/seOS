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

const USAGE: &str = "fetch [-v] [-I] [-X method] [-d data|@file] [-H 'Name: value']... [--cacert file.pem] [-o file [-C -]] <url>";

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
        eprintln!(
            "-X: the method; -d: a body (POST unless -X; @file: from the file); -H: a header;"
        );
        eprintln!("-I: HEAD, the headers to stdout; -C -: carry on into the -o file (Range).");
        eprintln!("http_proxy and https_proxy (host:port) are used if set.");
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

/// What to send, from the options.
struct Request<'a> {
    method: String,
    body: Option<Vec<u8>>,
    headers: Vec<&'a str>,
    head_only: bool,
}

impl Request<'_> {
    fn has(&self, name: &str) -> bool {
        self.headers.iter().any(|h| {
            h.split_once(':')
                .is_some_and(|(k, _)| k.trim().eq_ignore_ascii_case(name))
        })
    }
}

/// `host:port` of `http_proxy` (http URLs) or `https_proxy` (https), either case.
fn proxy(https: bool) -> Option<(String, u16)> {
    let name = if https { "https_proxy" } else { "http_proxy" };
    let value = libos::var(name).or_else(|| libos::var(&name.to_ascii_uppercase()))?;
    let url = if value.contains("://") {
        value.into()
    } else {
        format!("http://{value}")
    };
    let (_, host, port, _) = parse_url(&url).ok()?;
    Some((host, port))
}

/// The connection to the server, directly or through the proxy: plain HTTP is sent to the
/// proxy as is (`GET http://…`), HTTPS goes through a tunnel (`CONNECT host:port`).
fn open(
    https: bool,
    host: &str,
    port: u16,
    roots: &[tls::Certificate],
    via: Option<&(String, u16)>,
) -> tls::Result<Conn> {
    let Some((phost, pport)) = via else {
        return connect(https, host, port, roots);
    };
    let mut c = connect(false, phost, *pport, roots)?;
    if !https {
        return Ok(c);
    }
    let target = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    c.write_all(format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n").as_bytes())?;
    let mut buf = Vec::new();
    let n = read_head(&mut c, &mut buf)?;
    let status = String::from_utf8_lossy(&buf[..n]);
    if status.split_whitespace().nth(1) != Some("200") {
        eprintln!(
            "fetch: proxy {phost}:{pport}: {}",
            status.lines().next().unwrap_or("").trim()
        );
        return Err(Error::Refused.into());
    }
    let Conn::Plain(tcp) = c else { unreachable!() };
    Ok(Conn::Tls(tls::TlsStream::over(tcp, host, roots)?))
}

/// The value after `flag` (removed from `args` with it). `Err`: the flag without a value.
fn take<'a>(args: &mut Vec<&'a str>, flag: &str) -> Result<Option<&'a str>, ()> {
    match args.iter().position(|&a| a == flag) {
        Some(i) if i + 1 < args.len() => Ok(args.drain(i..i + 2).nth(1)),
        Some(_) => Err(()),
        None => Ok(None),
    }
}

/// `fetch [-v] [-I] [-X method] [-d data|@file] [-H 'Name: value']... [--cacert file.pem]
/// [-o file [-C -]] <url>`: HTTP/1.1 over TCP or TLS, through `http_proxy`/`https_proxy` if
/// set; follows up to 20 redirects; the status goes to stderr, the body to stdout or the file.
fn fetch(mut args: Vec<&str>) -> i64 {
    let flag = |args: &mut Vec<&str>, f: &str| {
        args.iter()
            .position(|&a| a == f)
            .map(|i| args.remove(i))
            .is_some()
    };
    let verbose = flag(&mut args, "-v");
    let head_only = flag(&mut args, "-I");
    let mut roots = Vec::new();
    let mut headers = Vec::new();
    let (Ok(cacert), Ok(out), Ok(method), Ok(data), Ok(resume)) = (
        take(&mut args, "--cacert"),
        take(&mut args, "-o"),
        take(&mut args, "-X"),
        take(&mut args, "-d"),
        take(&mut args, "-C"),
    ) else {
        return usage();
    };
    loop {
        match take(&mut args, "-H") {
            Ok(Some(h)) if h.contains(':') => headers.push(h),
            Ok(None) => break,
            _ => return usage(),
        }
    }
    // `-C -`: carry on from the end of the `-o` file.
    if resume.is_some_and(|r| r != "-") || (resume.is_some() && out.is_none()) {
        return usage();
    }
    if let Some(file) = cacert {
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
    }
    let body = match data {
        Some(d) => match d.strip_prefix('@') {
            Some(file) => match fs::read(file) {
                Ok(b) => Some(b),
                Err(e) => return fail(file, e),
            },
            None => Some(d.as_bytes().to_vec()),
        },
        None => None,
    };
    let mut req = Request {
        method: match (method, head_only, &body) {
            (Some(m), _, _) => m.into(),
            (None, true, _) => "HEAD".into(),
            (None, false, Some(_)) => "POST".into(),
            (None, false, None) => "GET".into(),
        },
        body,
        headers,
        head_only,
    };
    let [url] = args[..] else {
        return usage();
    };
    let offset = match (resume, out) {
        (Some(_), Some(path)) => fs::metadata(path).map_or(0, |m| m.size),
        _ => 0,
    };
    let mut url = url.to_string();
    for _ in 0..=20 {
        let (https, host, port, path) = match parse_url(&url) {
            Ok(u) => u,
            Err(e) => {
                eprintln!("fetch: {url}: {e}");
                return 1;
            }
        };
        let via = proxy(https);
        let start = libos::now();
        let mut stream = match open(https, &host, port, &roots, via.as_ref()) {
            Ok(s) => s,
            Err(e) => return report(&host, e),
        };
        if verbose {
            let us = (libos::now() - start).as_micros();
            let peer = stream
                .peer_addr()
                .map(|a| a.to_string())
                .unwrap_or_default();
            let through = via
                .as_ref()
                .map_or(String::new(), |(h, p)| format!(" via proxy {h}:{p}"));
            eprintln!("fetch: connected to {host}:{port} ({peer}){through} in {us} us");
        }
        // An IPv6 address goes in brackets, in `Host` and in URLs.
        let name = if host.contains(':') {
            format!("[{host}]")
        } else {
            host.clone()
        };
        let scheme = if https { "https" } else { "http" };
        // A plain HTTP proxy is given the whole URL.
        let target = if via.is_some() && !https {
            format!("{scheme}://{name}:{port}{path}")
        } else {
            path.clone()
        };
        let mut request = format!("{} {target} HTTP/1.1\r\n", req.method);
        for (k, v) in [
            ("Host", name.as_str()),
            ("User-Agent", "seOS-fetch/0.17"),
            ("Accept", "*/*"),
        ] {
            if !req.has(k) {
                request.push_str(&format!("{k}: {v}\r\n"));
            }
        }
        if offset > 0 {
            request.push_str(&format!("Range: bytes={offset}-\r\n"));
        }
        if let Some(b) = &req.body {
            if !req.has("content-type") {
                request.push_str("Content-Type: application/x-www-form-urlencoded\r\n");
            }
            request.push_str(&format!("Content-Length: {}\r\n", b.len()));
        }
        for h in &req.headers {
            request.push_str(&format!("{}\r\n", h.trim()));
        }
        request.push_str("Connection: close\r\n\r\n");
        let mut sent = stream.write_all(request.as_bytes());
        if let (Ok(()), Some(b)) = (&sent, &req.body) {
            sent = stream.write_all(b);
        }
        if let Err(e) = sent {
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
            // As browsers and curl do: 303, and a POST moved by 301/302, become a GET.
            if code == 303 || (matches!(code, 301 | 302) && req.method == "POST") {
                if !req.head_only {
                    req.method = "GET".into();
                }
                req.body = None;
            }
            url = if location.starts_with('/') {
                format!("{scheme}://{name}:{port}{location}")
            } else {
                location.into()
            };
            continue;
        }
        if req.head_only {
            let _ = libos::write_stdout(head.as_bytes());
            return if (200..400).contains(&code) { 0 } else { 1 };
        }
        if code == 416 && offset > 0 {
            eprintln!(
                "fetch: {} (the file is already complete)",
                status_line.trim()
            );
            return 0;
        }
        // 206: the rest, after what the file has; anything else is the whole thing again.
        let mut sink = match out {
            Some(path) if code == 206 && offset > 0 => match fs::File::append(path) {
                Ok(f) => Sink::File(f),
                Err(e) => return fail(path, e),
            },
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
        let result = if req.method == "HEAD" || code == 204 || code == 304 {
            Ok(0)
        } else if chunked {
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
    eprintln!("fetch: more than 20 redirects");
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
