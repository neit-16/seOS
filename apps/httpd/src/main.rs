//! `httpd [--tls] [port] [dir]`: serves the files of a directory
//! over HTTP, or HTTPS with `--tls`. Its own program (it was a command of
//! `core`): TLS makes it about 800 KB (programs with TLS may be up to 1 MB).
//!
//! HTTPS uses `/etc/ssl/httpd.pem` (certificate, readable by all) and `/etc/ssl/httpd.key`
//! (private key, root only). If they are missing, httpd (as root) makes a self-signed ECDSA
//! P-256 certificate for `localhost`, the host name, `<hostname>.local` and this machine's
//! addresses.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::net::IpAddr;
use core::time::Duration;

use libos::net::{TcpListener, TcpStream};
use libos::{Error, eprintln, fs, println};

libos::entry!(main);

const USAGE: &str = "httpd [--tls] [port] [dir]";
const CERT: &str = "/etc/ssl/httpd.pem";
const KEY: &str = "/etc/ssl/httpd.key";

fn main(args: libos::Args) -> i64 {
    let mut args: Vec<&str> = args.iter().skip(1).collect();
    if args.contains(&"--help") {
        eprintln!("usage: {USAGE}");
        eprintln!("Serves the files of dir (default /var/www) on port (80, or 8443 with --tls;");
        eprintln!("root only below 1024), one request at a time. --tls: HTTPS with {CERT},");
        eprintln!("made self-signed at the first start. One line per request; Ctrl+C stops.");
        return 0;
    }
    let tls = match args.iter().position(|&a| a == "--tls") {
        Some(i) => {
            args.remove(i);
            match server() {
                Ok(s) => Some(s),
                Err(e) => {
                    eprintln!("httpd: {e}");
                    return 1;
                }
            }
        }
        None => None,
    };
    let default = if tls.is_some() { 8443 } else { 80 };
    let port = match args.first().map(|p| p.parse::<u16>()) {
        Some(Ok(p)) => p,
        Some(Err(_)) => {
            eprintln!("usage: {USAGE}");
            return 2;
        }
        None => default,
    };
    let dir = args.get(1).copied().unwrap_or("/var/www");
    serve(port, dir, tls.as_ref())
}

/// The certificate and key, made first if missing.
fn server() -> Result<tls::Server, String> {
    if fs::metadata(CERT).is_err() || fs::metadata(KEY).is_err() {
        make_certificate()?;
    }
    let cert = fs::read(CERT).map_err(|e| format!("{CERT}: {e:?}"))?;
    let key = fs::read(KEY).map_err(|e| format!("{KEY}: {e:?} (root only)"))?;
    tls::Server::new(&cert, &key).map_err(|e| format!("{CERT}: {e}"))
}

fn make_certificate() -> Result<(), String> {
    let host = libos::sys::hostname().unwrap_or_else(|_| "seos".into());
    let local = format!("{host}.local");
    let mut ips: Vec<IpAddr> = alloc::vec!["127.0.0.1".parse().unwrap(), "::1".parse().unwrap()];
    let mut infos = [abi::IfInfo::default(); 4];
    let n = libos::sys::interfaces(&mut infos).unwrap_or(0);
    for a in infos[..n]
        .iter()
        .flat_map(|i| i.addrs[..i.naddr as usize].iter())
    {
        let ip = match a.family {
            4 => IpAddr::from(<[u8; 4]>::try_from(&a.addr[..4]).unwrap()),
            _ => IpAddr::from(a.addr),
        };
        if !ips.contains(&ip) {
            ips.push(ip);
        }
    }
    let (cert, key) = tls::self_signed(
        &format!("seOS httpd ({host})"),
        &["localhost", &host, &local],
        &ips,
    )
    .map_err(|e| format!("making a certificate: {e}"))?;
    let _ = fs::create_dir("/etc/ssl");
    // The key first, private (written by root, so root's), then the certificate for everyone.
    let mut f = fs::File::create(KEY).map_err(|e| format!("{KEY}: {e:?} (run as root once)"))?;
    let _ = libos::fs::chmod(KEY, 0o600);
    f.write_all(key.as_bytes())
        .map_err(|e| format!("{KEY}: {e:?}"))?;
    fs::write(CERT, cert.as_bytes()).map_err(|e| format!("{CERT}: {e:?}"))?;
    println!("httpd: made a self-signed certificate for localhost, {host}, {local}: {CERT}");
    Ok(())
}

/// A client's connection, plain or TLS.
#[allow(clippy::large_enum_variant)] // one at a time
enum Conn {
    Plain(TcpStream),
    Tls(tls::TlsStream),
}

impl Conn {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, Error> {
        match self {
            Conn::Plain(s) => s.read(buf),
            Conn::Tls(s) => s.read(buf).map_err(|_| Error::Closed),
        }
    }

    fn write_all(&mut self, buf: &[u8]) -> Result<(), Error> {
        match self {
            Conn::Plain(s) => s.write_all(buf),
            Conn::Tls(s) => s.write_all(buf).map_err(|_| Error::Closed),
        }
    }
}

fn serve(port: u16, dir: &str, tls: Option<&tls::Server>) -> i64 {
    let listener = match TcpListener::bind(port) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("httpd: port {port}: {e:?}");
            return 1;
        }
    };
    let scheme = if tls.is_some() { "https" } else { "http" };
    println!("httpd: serving {dir} on port {port} ({scheme}; Ctrl+C stops)");
    loop {
        let (stream, peer) = match listener.accept() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("httpd: accept: {e:?}");
                return 1;
            }
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        let mut conn = match tls {
            None => Conn::Plain(stream),
            Some(server) => match tls::TlsStream::accept(stream, server) {
                Ok(s) => Conn::Tls(s),
                Err(e) => {
                    println!("{peer} TLS handshake failed: {e}");
                    continue;
                }
            },
        };
        let mut buf = Vec::new();
        let Ok(n) = read_head(&mut conn, &mut buf) else {
            continue;
        };
        let head = String::from_utf8_lossy(&buf[..n]).into_owned();
        let mut words = head.lines().next().unwrap_or("").split_whitespace();
        let (method, target) = (words.next().unwrap_or(""), words.next().unwrap_or("/"));
        let path = target.split('?').next().unwrap_or("/");
        let (code, reason, body, kind) = respond(method, path, dir);
        let reply = format!(
            "HTTP/1.1 {code} {reason}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\nServer: seOS-httpd/0.18\r\n\r\n",
            body.len()
        );
        let sent = conn
            .write_all(reply.as_bytes())
            .and_then(|()| conn.write_all(&body));
        println!(
            "{peer} {method} {path} {code}{}",
            if sent.is_err() { " (not sent)" } else { "" }
        );
    }
}

fn respond(method: &str, path: &str, dir: &str) -> (u16, &'static str, Vec<u8>, &'static str) {
    if method != "GET" {
        return (
            405,
            "Method Not Allowed",
            b"method not allowed\n".to_vec(),
            "text/plain",
        );
    }
    if path.split('/').any(|p| p == "..") {
        return (403, "Forbidden", b"forbidden\n".to_vec(), "text/plain");
    }
    let file = if path.ends_with('/') {
        format!("{dir}{path}index.html")
    } else {
        format!("{dir}{path}")
    };
    match fs::read(&file) {
        Ok(data) => (200, "OK", data, content_type(&file)),
        Err(Error::NotPermitted) => (403, "Forbidden", b"forbidden\n".to_vec(), "text/plain"),
        Err(_) => (404, "Not Found", b"not found\n".to_vec(), "text/plain"),
    }
}

fn read_head(conn: &mut Conn, buf: &mut Vec<u8>) -> Result<usize, Error> {
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            return Ok(i + 4);
        }
        if buf.len() > 64 << 10 {
            return Err(Error::TooLarge);
        }
        let n = conn.read(&mut chunk)?;
        if n == 0 {
            return Err(Error::Closed);
        }
        buf.extend_from_slice(&chunk[..n]);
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
