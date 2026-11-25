//! TLS for applications (ADR-29): client and server connections over
//! `libos::net::TcpStream`, in the application's own process. rustls (TLS 1.3 and 1.2, AEAD suites only) with ring;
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
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::UnbufferedServerConnection;
use rustls::time_provider::TimeProvider;
use rustls::unbuffered::{ConnectionState, EncodeError, EncryptError, InsufficientSizeError};
use rustls::{CertificateError, ClientConfig, RootCertStore, ServerConfig};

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

impl Error {
    /// whether the server's certificate was refused (not trusted, expired, for
    /// another name...), as opposed to a failed connection or protocol.
    pub fn is_certificate(&self) -> bool {
        matches!(self, Error::Tls(rustls::Error::InvalidCertificate(_)))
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

/// A TLS connection, client or server. Data is checked and decrypted as it is read.
pub struct TlsStream {
    conn: Side,
    io: Io,
}

#[allow(clippy::large_enum_variant)] // one per connection
enum Side {
    Client(UnbufferedClientConnection),
    Server(UnbufferedServerConnection),
}

struct Io {
    tcp: TcpStream,
    /// Bytes from the peer not yet processed: `incoming[..filled]`.
    incoming: Vec<u8>,
    filled: usize,
    outgoing: Vec<u8>,
    /// Decrypted data not yet read: `plain[taken..]`.
    plain: Vec<u8>,
    taken: usize,
    eof: bool,
}

/// A server's certificate and key, ready for `TlsStream::accept`.
pub struct Server(Arc<ServerConfig>);

impl Server {
    /// From PEM texts: the certificate chain (the server's first) and its private key
    /// (PKCS#8, as `self_signed` makes it).
    pub fn new(cert_pem: &[u8], key_pem: &[u8]) -> Result<Server> {
        let certs = certificates(cert_pem)?;
        let key = PrivateKeyDer::from_pem_slice(key_pem).map_err(|_| Error::BadCertificateFile)?;
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = ServerConfig::builder_with_details(provider, Arc::new(Clock))
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(certs, key)?;
        Ok(Server(Arc::new(config)))
    }
}

/// A new ECDSA P-256 key and a certificate for it signed by itself, valid from a day ago for
/// 397 days (what browsers accept), for these names and addresses: (certificate PEM, key PEM).
pub fn self_signed(
    common_name: &str,
    dns_names: &[&str],
    ips: &[core::net::IpAddr],
) -> Result<(alloc::string::String, alloc::string::String)> {
    use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
    let fail = |what: &str| Error::Tls(rustls::Error::General(what.into()));
    let rng = ring::rand::SystemRandom::new();
    let alg = &ECDSA_P256_SHA256_ASN1_SIGNING;
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(alg, &rng).map_err(|_| fail("key generation"))?;
    let key = EcdsaKeyPair::from_pkcs8(alg, pkcs8.as_ref(), &rng).map_err(|_| fail("key"))?;
    let mut serial = [0u8; 16];
    libos::random(&mut serial)?;
    let now = libos::wall_clock().unwrap_or(CLOCK_FLOOR).max(CLOCK_FLOOR);
    let params = x509::Params {
        common_name,
        dns_names,
        ips,
        serial,
        not_before: now - 86_400,
        not_after: now + 397 * 86_400,
        public_key: key.public_key().as_ref(),
    };
    let tbs = x509::tbs(&params);
    let sig = key.sign(&rng, &tbs).map_err(|_| fail("signing"))?;
    let cert = x509::certificate(&tbs, sig.as_ref());
    Ok((
        x509::pem("CERTIFICATE", &cert),
        x509::pem("PRIVATE KEY", pkcs8.as_ref()),
    ))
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
        TlsStream::handshake(Side::Client(conn), tcp)
    }

    /// The server side of a connection just accepted: the handshake with `server`'s
    /// certificate. `tcp`'s read timeout bounds a client that stalls.
    pub fn accept(tcp: TcpStream, server: &Server) -> Result<TlsStream> {
        let conn = UnbufferedServerConnection::new(server.0.clone())?;
        TlsStream::handshake(Side::Server(conn), tcp)
    }

    fn handshake(conn: Side, tcp: TcpStream) -> Result<TlsStream> {
        let mut stream = TlsStream {
            conn,
            io: Io {
                tcp,
                incoming: vec![0; 2 * RECORD],
                filled: 0,
                outgoing: Vec::new(),
                plain: Vec::new(),
                taken: 0,
                eof: false,
            },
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

    /// The peer's address (for a client: which of the server's addresses answered).
    pub fn peer_addr(&self) -> Result<core::net::SocketAddr> {
        Ok(self.io.tcp.peer_addr()?)
    }

    /// Reads decrypted data, waiting for at least one byte; 0 once the server closed.
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        loop {
            if self.io.taken < self.io.plain.len() {
                let n = buf.len().min(self.io.plain.len() - self.io.taken);
                buf[..n].copy_from_slice(&self.io.plain[self.io.taken..self.io.taken + n]);
                self.io.taken += n;
                if self.io.taken == self.io.plain.len() {
                    self.io.plain.clear();
                    self.io.taken = 0;
                }
                return Ok(n);
            }
            if self.io.eof {
                return Ok(0);
            }
            match self.turn(&[])? {
                Next::Again => {}
                Next::Read | Next::Ready => {
                    // A server that closes TCP without TLS's close_notify: the end of the data
                    // (HTTP's own framing tells a cut-off body).
                    self.io.eof = !self.receive()?;
                }
                Next::Closed | Next::Sent(_) => self.io.eof = true,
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
        let io = &mut self.io;
        let incoming = &mut io.incoming[..io.filled];
        let (tcp, outgoing, plain) = (&mut io.tcp, &mut io.outgoing, &mut io.plain);
        let (next, discard) = match &mut self.conn {
            Side::Client(c) => {
                let status = c.process_tls_records(incoming);
                step(status.state, status.discard, tcp, outgoing, plain, send)?
            }
            Side::Server(c) => {
                let status = c.process_tls_records(incoming);
                step(status.state, status.discard, tcp, outgoing, plain, send)?
            }
        };
        io.incoming.copy_within(discard..io.filled, 0);
        io.filled -= discard;
        Ok(next)
    }

    /// Reads more bytes from the peer; false once it closed.
    fn receive(&mut self) -> Result<bool> {
        let io = &mut self.io;
        if io.filled == io.incoming.len() {
            io.incoming.resize(io.incoming.len() + RECORD, 0);
        }
        let n = io.tcp.read(&mut io.incoming[io.filled..])?;
        io.filled += n;
        Ok(n > 0)
    }
}

/// What to do in `state` (client or server alike); also how many incoming bytes are done with.
fn step<Data>(
    state: core::result::Result<ConnectionState<'_, '_, Data>, rustls::Error>,
    mut discard: usize,
    tcp: &mut TcpStream,
    outgoing: &mut Vec<u8>,
    plain: &mut Vec<u8>,
    send: &[u8],
) -> Result<(Next, usize)> {
    let next = match state? {
        ConnectionState::EncodeTlsData(mut s) => {
            fill(outgoing, |out| {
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
            tcp.write_all(outgoing)?;
            outgoing.clear();
            s.done();
            Next::Again
        }
        ConnectionState::BlockedHandshake => Next::Read,
        ConnectionState::ReadTraffic(mut r) => {
            while let Some(record) = r.next_record() {
                let record = record?;
                discard += record.discard;
                plain.extend_from_slice(record.payload);
            }
            Next::Again
        }
        ConnectionState::WriteTraffic(mut w) if !send.is_empty() => {
            fill(outgoing, |out| {
                w.encrypt(send, out).map_err(|e| match e {
                    EncryptError::InsufficientSize(InsufficientSizeError { required_size }) => {
                        Ok(required_size)
                    }
                    e => Err(Error::Tls(rustls::Error::General(alloc::format!("{e}")))),
                })
            })?;
            tcp.write_all(outgoing)?;
            outgoing.clear();
            Next::Sent(send.len())
        }
        ConnectionState::WriteTraffic(_) => Next::Ready,
        ConnectionState::PeerClosed | ConnectionState::Closed => Next::Closed,
        _ => Next::Read, // early data: never offered here
    };
    Ok((next, discard))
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
