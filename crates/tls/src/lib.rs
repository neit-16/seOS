//! TLS for applications (ADR-29): a client connection over `libos::net::TcpStream`,
//! in the application's own process. rustls (TLS 1.3 and 1.2, AEAD suites only) with ring;
//! certificates checked against Mozilla's root list (`webpki-roots`) and the wall clock, which
//! `net` sets by SNTP. There is no way to skip the check.
#![no_std]

extern crate alloc;

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;
use core::time::Duration;

use libos::net::TcpStream;
use rustls::client::UnbufferedClientConnection;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::time_provider::TimeProvider;
use rustls::unbuffered::{ConnectionState, EncodeError, EncryptError, InsufficientSizeError};
use rustls::{CertificateError, ClientConfig, RootCertStore};

/// Release images' file times (2026-11-17): a clock before this is surely wrong.
const CLOCK_FLOOR: u64 = 1_794_873_600;
/// Plain text per record we send (TLS's maximum).
const RECORD: usize = 16 << 10;

#[derive(Debug)]
pub enum Error {
    /// The TCP connection or name lookup failed.
    Net(libos::Error),
    /// The handshake or a record failed; certificate problems are here.
    Tls(rustls::Error),
    /// The server closed the connection during the handshake.
    Closed,
    /// `--cacert`: the file holds no usable certificate.
    BadCertificateFile,
}

impl From<libos::Error> for Error {
    fn from(e: libos::Error) -> Self {
        Error::Net(e)
    }
}

impl From<rustls::Error> for Error {
    fn from(e: rustls::Error) -> Self {
        Error::Tls(e)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        use CertificateError::*;
        let clock_wrong = libos::wall_clock().is_ok_and(|t| t < CLOCK_FLOOR);
        match self {
            Error::Net(e) => write!(f, "{e:?}"),
            Error::Closed => write!(
                f,
                "the server closed the connection during the TLS handshake"
            ),
            Error::BadCertificateFile => write!(f, "no certificate in the file (PEM expected)"),
            Error::Tls(rustls::Error::InvalidCertificate(e)) => match e {
                Expired | ExpiredContext { .. } | NotValidYet | NotValidYetContext { .. }
                    if clock_wrong =>
                {
                    write!(f, "the system clock is wrong; check it with `date`")
                }
                Expired | ExpiredContext { .. } => {
                    write!(f, "the server's certificate has expired")
                }
                NotValidYet | NotValidYetContext { .. } => {
                    write!(f, "the server's certificate is not valid yet")
                }
                NotValidForName | NotValidForNameContext { .. } => {
                    write!(f, "the server's certificate is for another name")
                }
                UnknownIssuer => write!(
                    f,
                    "the server's certificate is not from a trusted authority (self-signed or unknown)"
                ),
                Revoked => write!(f, "the server's certificate was revoked"),
                e => write!(f, "bad certificate from the server: {e:?}"),
            },
            Error::Tls(rustls::Error::AlertReceived(a)) => {
                write!(f, "the server refused the connection ({a:?})")
            }
            Error::Tls(e) => write!(f, "TLS: {e}"),
        }
    }
}

pub type Result<T> = core::result::Result<T, Error>;
pub type Certificate = CertificateDer<'static>;

/// Certificates' validity is checked against the wall clock.
#[derive(Debug)]
struct Clock;

impl TimeProvider for Clock {
    fn current_time(&self) -> Option<UnixTime> {
        let secs = libos::wall_clock().ok()?;
        Some(UnixTime::since_unix_epoch(Duration::from_secs(secs)))
    }
}

/// Random bytes for ring (keys, nonces): `devices`' generator.
fn random(buf: &mut [u8]) -> core::result::Result<(), getrandom::Error> {
    libos::random(buf).map_err(|_| getrandom::Error::UNSUPPORTED)
}
getrandom::register_custom_getrandom!(random);

/// The CA certificates in a PEM file's text (`fetch --cacert`).
pub fn certificates(pem: &[u8]) -> Result<Vec<CertificateDer<'static>>> {
    let certs: Vec<_> = CertificateDer::pem_slice_iter(pem)
        .filter_map(core::result::Result::ok)
        .collect();
    if certs.is_empty() {
        return Err(Error::BadCertificateFile);
    }
    Ok(certs)
}

enum Next {
    /// Handled something; ask again.
    Again,
    /// More bytes from the server are needed.
    Read,
    /// The handshake is done and nothing is waiting.
    Ready,
    /// This many bytes of the data to send were sent.
    Sent(usize),
    /// The server ended the TLS session.
    Closed,
}

/// A TLS client connection. Data is checked and decrypted as it is read.
pub struct TlsStream {
    conn: UnbufferedClientConnection,
    tcp: TcpStream,
    /// Bytes from the server not yet processed: `incoming[..filled]`.
    incoming: Vec<u8>,
    filled: usize,
    outgoing: Vec<u8>,
    /// Decrypted data not yet read: `plain[taken..]`.
    plain: Vec<u8>,
    taken: usize,
    eof: bool,
}

impl TlsStream {
    /// Connects to `host:port` and completes the handshake; the certificate must be valid for
    /// `host`, from Mozilla's roots or `extra_roots`. `timeout`: of the TCP connect and of each
    /// read (`None`: 10 s and 30 s).
    pub fn connect(
        host: &str,
        port: u16,
        extra_roots: &[CertificateDer<'static>],
        timeout: Option<Duration>,
    ) -> Result<TlsStream> {
        let tcp = TcpStream::connect_host(host, port, timeout)?;
        tcp.set_read_timeout(Some(timeout.unwrap_or(Duration::from_secs(30))))?;
        TlsStream::over(tcp, host, extra_roots)
    }

    /// The handshake over a connection already made (to `host`, or a tunnel to it through a
    /// proxy: `CONNECT`).
    pub fn over(
        tcp: TcpStream,
        host: &str,
        extra_roots: &[CertificateDer<'static>],
    ) -> Result<TlsStream> {
        let name = ServerName::try_from(host)
            .map_err(|_| Error::Tls(rustls::Error::General("bad host name".into())))?
            .to_owned();
        let mut roots = RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        for cert in extra_roots {
            roots.add(cert.clone())?;
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = ClientConfig::builder_with_details(provider, Arc::new(Clock))
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let conn = UnbufferedClientConnection::new(Arc::new(config), name)?;
        let mut stream = TlsStream {
            conn,
            tcp,
            incoming: vec![0; 2 * RECORD],
            filled: 0,
            outgoing: Vec::new(),
            plain: Vec::new(),
            taken: 0,
            eof: false,
        };
        loop {
            match stream.turn(&[])? {
                Next::Again => {}
                Next::Read if stream.receive()? => {}
                Next::Read | Next::Closed => return Err(Error::Closed),
                Next::Ready | Next::Sent(_) => return Ok(stream),
            }
        }
    }

    /// The server's address (which of its addresses answered).
    pub fn peer_addr(&self) -> Result<core::net::SocketAddr> {
        Ok(self.tcp.peer_addr()?)
    }

    /// Reads decrypted data, waiting for at least one byte; 0 once the server closed.
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        loop {
            if self.taken < self.plain.len() {
                let n = buf.len().min(self.plain.len() - self.taken);
                buf[..n].copy_from_slice(&self.plain[self.taken..self.taken + n]);
                self.taken += n;
                if self.taken == self.plain.len() {
                    self.plain.clear();
                    self.taken = 0;
                }
                return Ok(n);
            }
            if self.eof {
                return Ok(0);
            }
            match self.turn(&[])? {
                Next::Again => {}
                Next::Read | Next::Ready => {
                    // A server that closes TCP without TLS's close_notify: the end of the data
                    // (HTTP's own framing tells a cut-off body).
                    self.eof = !self.receive()?;
                }
                Next::Closed | Next::Sent(_) => self.eof = true,
            }
        }
    }

    /// Encrypts and sends some of `buf`; how much.
    pub fn write(&mut self, buf: &[u8]) -> Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let buf = &buf[..buf.len().min(RECORD)];
        loop {
            match self.turn(buf)? {
                Next::Sent(n) => return Ok(n),
                Next::Again => {}
                Next::Read if self.receive()? => {}
                Next::Read | Next::Ready | Next::Closed => return Err(Error::Closed),
            }
        }
    }

    pub fn write_all(&mut self, mut buf: &[u8]) -> Result<()> {
        while !buf.is_empty() {
            let n = self.write(buf)?;
            buf = &buf[n..];
        }
        Ok(())
    }

    /// One step of rustls's state machine; `send` is encrypted and sent if it may be.
    fn turn(&mut self, send: &[u8]) -> Result<Next> {
        let status = self
            .conn
            .process_tls_records(&mut self.incoming[..self.filled]);
        let mut discard = status.discard;
        let next = match status.state? {
            ConnectionState::EncodeTlsData(mut s) => {
                fill(&mut self.outgoing, |out| {
                    s.encode(out).map_err(|e| match e {
                        EncodeError::InsufficientSize(InsufficientSizeError { required_size }) => {
                            Ok(required_size)
                        }
                        e => Err(Error::Tls(rustls::Error::General(alloc::format!("{e}")))),
                    })
                })?;
                Next::Again
            }
            ConnectionState::TransmitTlsData(s) => {
                self.tcp.write_all(&self.outgoing)?;
                self.outgoing.clear();
                s.done();
                Next::Again
            }
            ConnectionState::BlockedHandshake => Next::Read,
            ConnectionState::ReadTraffic(mut r) => {
                while let Some(record) = r.next_record() {
                    let record = record?;
                    discard += record.discard;
                    self.plain.extend_from_slice(record.payload);
                }
                Next::Again
            }
            ConnectionState::WriteTraffic(mut w) if !send.is_empty() => {
                fill(&mut self.outgoing, |out| {
                    w.encrypt(send, out).map_err(|e| match e {
                        EncryptError::InsufficientSize(InsufficientSizeError { required_size }) => {
                            Ok(required_size)
                        }
                        e => Err(Error::Tls(rustls::Error::General(alloc::format!("{e}")))),
                    })
                })?;
                self.tcp.write_all(&self.outgoing)?;
                self.outgoing.clear();
                Next::Sent(send.len())
            }
            ConnectionState::WriteTraffic(_) => Next::Ready,
            ConnectionState::PeerClosed | ConnectionState::Closed => Next::Closed,
            _ => Next::Read, // early data: a client never gets it
        };
        self.incoming.copy_within(discard..self.filled, 0);
        self.filled -= discard;
        Ok(next)
    }

    /// Reads more bytes from the server; false once it closed.
    fn receive(&mut self) -> Result<bool> {
        if self.filled == self.incoming.len() {
            self.incoming.resize(self.incoming.len() + RECORD, 0);
        }
        let n = self.tcp.read(&mut self.incoming[self.filled..])?;
        self.filled += n;
        Ok(n > 0)
    }
}

/// Appends what `encode` writes to `out`, growing it to the size it asks for.
fn fill(
    out: &mut Vec<u8>,
    mut encode: impl FnMut(&mut [u8]) -> core::result::Result<usize, Result<usize>>,
) -> Result<()> {
    let start = out.len();
    out.resize(start + 1024, 0);
    loop {
        match encode(&mut out[start..]) {
            Ok(n) => {
                out.truncate(start + n);
                return Ok(());
            }
            Err(Ok(required)) => out.resize(start + required, 0),
            Err(Err(e)) => {
                out.truncate(start);
                return Err(e);
            }
        }
    }
}
