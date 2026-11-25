//! `wasi:http` for components (ADR-43).
//!
//! - `incoming-handler`: a component that exports it is served (`serve`): `/bin/aot` listens on
//!   the port of its one `listen tcp PORT` rule and calls `handle` once per request, each in a
//!   new store (its own fuel and memory limit), as `wasmtime serve` does. HTTP/1.1, one request
//!   per connection.
//! - `outgoing-handler`: HTTP/1.1 requests, to hosts the `connect tcp` rules allow (by the name
//!   the component gives). The request goes out when the component asks for the response, so its
//!   body is complete by then.
//! - Headers and bodies live in the store (`Http`); a store lasts one request when serving.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use libos::net::TcpStream;
use wasmtime::component::Resource;

use crate::p2::wasi::http::outgoing_handler;
use crate::p2::wasi::http::types::{self as h, ErrorCode, HeaderError, Method, Scheme};
use crate::p2::{Input, IoError, Output, Pollable, State};

/// The most a request or response may hold in headers, and in a body.
const HEAD_MAX: usize = 64 << 10;
const BODY_MAX: usize = 64 << 20;

/// The headers and bodies of a store (indices are their ids).
#[derive(Default)]
pub struct Http {
    pub fields: Vec<Vec<(String, Vec<u8>)>>,
    pub bodies: Vec<Vec<u8>>,
    /// What `response-outparam.set` gave: status, headers, body.
    pub response: Option<Result<(u16, usize, usize), ErrorCode>>,
}

/// `fields` (headers, trailers): which, and whether the component may change them.
pub struct Fields {
    id: usize,
    mutable: bool,
}
pub struct InRequest {
    method: Method,
    path: Option<String>,
    authority: Option<String>,
    headers: usize,
    body: Option<usize>,
}
pub struct OutRequest {
    method: Method,
    scheme: Option<Scheme>,
    authority: Option<String>,
    path: Option<String>,
    headers: usize,
    body: usize,
    body_taken: bool,
}
pub struct ReqOptions {
    connect: Option<u64>,
}
pub struct ResponseOut;
pub struct InResponse {
    status: u16,
    headers: usize,
    body: Option<usize>,
}
pub struct InBody(usize);
pub struct FutureTrailers;
pub struct OutResponse {
    status: u16,
    headers: usize,
    body: usize,
    body_taken: bool,
}
pub struct OutBody(usize);
/// A request not sent yet (`get` sends it), or its answer.
pub struct FutureResponse {
    request: Option<OutRequest>,
    timeout: Option<u64>,
    answer: Option<Result<InResponse, ErrorCode>>,
}

impl State {
    fn new_fields(&mut self, list: Vec<(String, Vec<u8>)>) -> usize {
        self.http.fields.push(list);
        self.http.fields.len() - 1
    }

    fn new_body(&mut self, data: Vec<u8>) -> usize {
        self.http.bodies.push(data);
        self.http.bodies.len() - 1
    }

    /// A body's bytes from `pos` (for `Input::Mem`).
    pub(crate) fn body_read(&mut self, id: usize, pos: usize, len: usize) -> &[u8] {
        let b = &self.http.bodies[id];
        &b[pos.min(b.len())..(pos + len).min(b.len())]
    }

    /// Adds to a body (for `Output::Mem`); false past `BODY_MAX`.
    pub(crate) fn body_write(&mut self, id: usize, data: &[u8]) -> bool {
        let b = &mut self.http.bodies[id];
        if b.len() + data.len() > BODY_MAX {
            return false;
        }
        b.extend_from_slice(data);
        true
    }
}

/// A header name a request or response may carry, written lowercase.
fn header_name(name: &str) -> Result<String, HeaderError> {
    let token = |c: char| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c);
    if name.is_empty() || !name.chars().all(token) {
        return Err(HeaderError::InvalidSyntax);
    }
    let name = name.to_ascii_lowercase();
    // What the connection itself decides.
    if matches!(
        name.as_str(),
        "connection" | "keep-alive" | "proxy-connection" | "transfer-encoding" | "upgrade"
    ) {
        return Err(HeaderError::Forbidden);
    }
    Ok(name)
}

fn header_value(v: &[u8]) -> Result<(), HeaderError> {
    if v.iter().any(|&b| b == b'\r' || b == b'\n' || b == 0) {
        return Err(HeaderError::InvalidSyntax);
    }
    Ok(())
}

impl h::Host for State {
    fn http_error_code(&mut self, _e: Resource<IoError>) -> wasmtime::Result<Option<ErrorCode>> {
        Ok(None)
    }
}

impl h::HostFields for State {
    fn new(&mut self) -> wasmtime::Result<Resource<Fields>> {
        let id = self.new_fields(Vec::new());
        Ok(self.table.push(Fields { id, mutable: true })?)
    }
    fn from_list(
        &mut self,
        entries: Vec<(String, Vec<u8>)>,
    ) -> wasmtime::Result<Result<Resource<Fields>, HeaderError>> {
        let mut list = Vec::new();
        for (n, v) in entries {
            match header_name(&n).and_then(|n| header_value(&v).map(|()| n)) {
                Ok(n) => list.push((n, v)),
                Err(e) => return Ok(Err(e)),
            }
        }
        let id = self.new_fields(list);
        Ok(Ok(self.table.push(Fields { id, mutable: true })?))
    }
    fn get(&mut self, f: Resource<Fields>, name: String) -> wasmtime::Result<Vec<Vec<u8>>> {
        let id = self.table.get(&f)?.id;
        let name = name.to_ascii_lowercase();
        Ok(self.http.fields[id]
            .iter()
            .filter(|(n, _)| *n == name)
            .map(|(_, v)| v.clone())
            .collect())
    }
    fn has(&mut self, f: Resource<Fields>, name: String) -> wasmtime::Result<bool> {
        let id = self.table.get(&f)?.id;
        let name = name.to_ascii_lowercase();
        Ok(self.http.fields[id].iter().any(|(n, _)| *n == name))
    }
    fn set(
        &mut self,
        f: Resource<Fields>,
        name: String,
        values: Vec<Vec<u8>>,
    ) -> wasmtime::Result<Result<(), HeaderError>> {
        let Fields { id, mutable } = *self.table.get(&f)?;
        if !mutable {
            return Ok(Err(HeaderError::Immutable));
        }
        let name = match header_name(&name) {
            Ok(n) => n,
            Err(e) => return Ok(Err(e)),
        };
        if let Some(e) = values.iter().find_map(|v| header_value(v).err()) {
            return Ok(Err(e));
        }
        let list = &mut self.http.fields[id];
        list.retain(|(n, _)| *n != name);
        list.extend(values.into_iter().map(|v| (name.clone(), v)));
        Ok(Ok(()))
    }
    fn delete(
        &mut self,
        f: Resource<Fields>,
        name: String,
    ) -> wasmtime::Result<Result<(), HeaderError>> {
        let Fields { id, mutable } = *self.table.get(&f)?;
        if !mutable {
            return Ok(Err(HeaderError::Immutable));
        }
        let name = name.to_ascii_lowercase();
        self.http.fields[id].retain(|(n, _)| *n != name);
        Ok(Ok(()))
    }
    fn append(
        &mut self,
        f: Resource<Fields>,
        name: String,
        value: Vec<u8>,
    ) -> wasmtime::Result<Result<(), HeaderError>> {
        let Fields { id, mutable } = *self.table.get(&f)?;
        if !mutable {
            return Ok(Err(HeaderError::Immutable));
        }
        match header_name(&name).and_then(|n| header_value(&value).map(|()| n)) {
            Ok(n) => {
                self.http.fields[id].push((n, value));
                Ok(Ok(()))
            }
            Err(e) => Ok(Err(e)),
        }
    }
    fn entries(&mut self, f: Resource<Fields>) -> wasmtime::Result<Vec<(String, Vec<u8>)>> {
        let id = self.table.get(&f)?.id;
        Ok(self.http.fields[id].clone())
    }
    fn clone(&mut self, f: Resource<Fields>) -> wasmtime::Result<Resource<Fields>> {
        let id = self.table.get(&f)?.id;
        let copy = self.http.fields[id].clone();
        let id = self.new_fields(copy);
        Ok(self.table.push(Fields { id, mutable: true })?)
    }
    fn drop(&mut self, f: Resource<Fields>) -> wasmtime::Result<()> {
        self.table.delete(f)?;
        Ok(())
    }
}

impl Copy for Fields {}
impl Clone for Fields {
    fn clone(&self) -> Fields {
        *self
    }
}

impl h::HostIncomingRequest for State {
    fn method(&mut self, r: Resource<InRequest>) -> wasmtime::Result<Method> {
        Ok(self.table.get(&r)?.method.clone())
    }
    fn path_with_query(&mut self, r: Resource<InRequest>) -> wasmtime::Result<Option<String>> {
        Ok(self.table.get(&r)?.path.clone())
    }
    fn scheme(&mut self, _r: Resource<InRequest>) -> wasmtime::Result<Option<Scheme>> {
        Ok(Some(Scheme::Http))
    }
    fn authority(&mut self, r: Resource<InRequest>) -> wasmtime::Result<Option<String>> {
        Ok(self.table.get(&r)?.authority.clone())
    }
    fn headers(&mut self, r: Resource<InRequest>) -> wasmtime::Result<Resource<Fields>> {
        let id = self.table.get(&r)?.headers;
        Ok(self.table.push(Fields { id, mutable: false })?)
    }
    fn consume(
        &mut self,
        r: Resource<InRequest>,
    ) -> wasmtime::Result<Result<Resource<InBody>, ()>> {
        match self.table.get_mut(&r)?.body.take() {
            Some(b) => Ok(Ok(self.table.push(InBody(b))?)),
            None => Ok(Err(())),
        }
    }
    fn drop(&mut self, r: Resource<InRequest>) -> wasmtime::Result<()> {
        self.table.delete(r)?;
        Ok(())
    }
}

impl h::HostOutgoingRequest for State {
    fn new(&mut self, headers: Resource<Fields>) -> wasmtime::Result<Resource<OutRequest>> {
        let id = self.table.delete(headers)?.id;
        let body = self.new_body(Vec::new());
        Ok(self.table.push(OutRequest {
            method: Method::Get,
            scheme: None,
            authority: None,
            path: None,
            headers: id,
            body,
            body_taken: false,
        })?)
    }
    fn body(&mut self, r: Resource<OutRequest>) -> wasmtime::Result<Result<Resource<OutBody>, ()>> {
        let req = self.table.get_mut(&r)?;
        if req.body_taken {
            return Ok(Err(()));
        }
        req.body_taken = true;
        let b = req.body;
        Ok(Ok(self.table.push(OutBody(b))?))
    }
    fn method(&mut self, r: Resource<OutRequest>) -> wasmtime::Result<Method> {
        Ok(self.table.get(&r)?.method.clone())
    }
    fn set_method(
        &mut self,
        r: Resource<OutRequest>,
        m: Method,
    ) -> wasmtime::Result<Result<(), ()>> {
        if let Method::Other(s) = &m
            && (s.is_empty() || s.contains(|c: char| !c.is_ascii_alphabetic()))
        {
            return Ok(Err(()));
        }
        self.table.get_mut(&r)?.method = m;
        Ok(Ok(()))
    }
    fn path_with_query(&mut self, r: Resource<OutRequest>) -> wasmtime::Result<Option<String>> {
        Ok(self.table.get(&r)?.path.clone())
    }
    fn set_path_with_query(
        &mut self,
        r: Resource<OutRequest>,
        p: Option<String>,
    ) -> wasmtime::Result<Result<(), ()>> {
        if p.as_ref()
            .is_some_and(|p| p.contains(|c: char| c.is_ascii_whitespace()))
        {
            return Ok(Err(()));
        }
        self.table.get_mut(&r)?.path = p;
        Ok(Ok(()))
    }
    fn scheme(&mut self, r: Resource<OutRequest>) -> wasmtime::Result<Option<Scheme>> {
        Ok(self.table.get(&r)?.scheme.clone())
    }
    fn set_scheme(
        &mut self,
        r: Resource<OutRequest>,
        s: Option<Scheme>,
    ) -> wasmtime::Result<Result<(), ()>> {
        self.table.get_mut(&r)?.scheme = s;
        Ok(Ok(()))
    }
    fn authority(&mut self, r: Resource<OutRequest>) -> wasmtime::Result<Option<String>> {
        Ok(self.table.get(&r)?.authority.clone())
    }
    fn set_authority(
        &mut self,
        r: Resource<OutRequest>,
        a: Option<String>,
    ) -> wasmtime::Result<Result<(), ()>> {
        if a.as_ref()
            .is_some_and(|a| a.contains(|c: char| c.is_ascii_whitespace() || c == '/'))
        {
            return Ok(Err(()));
        }
        self.table.get_mut(&r)?.authority = a;
        Ok(Ok(()))
    }
    fn headers(&mut self, r: Resource<OutRequest>) -> wasmtime::Result<Resource<Fields>> {
        let id = self.table.get(&r)?.headers;
        Ok(self.table.push(Fields { id, mutable: true })?)
    }
    fn drop(&mut self, r: Resource<OutRequest>) -> wasmtime::Result<()> {
        self.table.delete(r)?;
        Ok(())
    }
}

impl h::HostRequestOptions for State {
    fn new(&mut self) -> wasmtime::Result<Resource<ReqOptions>> {
        Ok(self.table.push(ReqOptions { connect: None })?)
    }
    fn connect_timeout(&mut self, o: Resource<ReqOptions>) -> wasmtime::Result<Option<u64>> {
        Ok(self.table.get(&o)?.connect)
    }
    fn set_connect_timeout(
        &mut self,
        o: Resource<ReqOptions>,
        d: Option<u64>,
    ) -> wasmtime::Result<Result<(), ()>> {
        self.table.get_mut(&o)?.connect = d;
        Ok(Ok(()))
    }
    fn first_byte_timeout(&mut self, _o: Resource<ReqOptions>) -> wasmtime::Result<Option<u64>> {
        Ok(None)
    }
    fn set_first_byte_timeout(
        &mut self,
        _o: Resource<ReqOptions>,
        _d: Option<u64>,
    ) -> wasmtime::Result<Result<(), ()>> {
        // Not kept: a read waits as `net` decides.
        Ok(Err(()))
    }
    fn between_bytes_timeout(&mut self, _o: Resource<ReqOptions>) -> wasmtime::Result<Option<u64>> {
        Ok(None)
    }
    fn set_between_bytes_timeout(
        &mut self,
        _o: Resource<ReqOptions>,
        _d: Option<u64>,
    ) -> wasmtime::Result<Result<(), ()>> {
        Ok(Err(()))
    }
    fn drop(&mut self, o: Resource<ReqOptions>) -> wasmtime::Result<()> {
        self.table.delete(o)?;
        Ok(())
    }
}

impl h::HostResponseOutparam for State {
    // `@unstable` in WASI 0.2.12: never linked (`LinkOptions` keeps unstable parts off).
    fn send_informational(
        &mut self,
        _p: Resource<ResponseOut>,
        _status: u16,
        headers: Resource<Fields>,
    ) -> wasmtime::Result<Result<(), ErrorCode>> {
        self.table.delete(headers)?;
        Ok(Err(ErrorCode::InternalError(Some(String::from(
            "not offered",
        )))))
    }
    fn set(
        &mut self,
        p: Resource<ResponseOut>,
        r: Result<Resource<OutResponse>, ErrorCode>,
    ) -> wasmtime::Result<()> {
        self.table.delete(p)?;
        let r = match r {
            Ok(resp) => {
                let o = self.table.delete(resp)?;
                Ok((o.status, o.headers, o.body))
            }
            Err(e) => Err(e),
        };
        self.http.response = Some(r);
        Ok(())
    }
    fn drop(&mut self, p: Resource<ResponseOut>) -> wasmtime::Result<()> {
        self.table.delete(p)?;
        Ok(())
    }
}

impl h::HostIncomingResponse for State {
    fn status(&mut self, r: Resource<InResponse>) -> wasmtime::Result<u16> {
        Ok(self.table.get(&r)?.status)
    }
    fn headers(&mut self, r: Resource<InResponse>) -> wasmtime::Result<Resource<Fields>> {
        let id = self.table.get(&r)?.headers;
        Ok(self.table.push(Fields { id, mutable: false })?)
    }
    fn consume(
        &mut self,
        r: Resource<InResponse>,
    ) -> wasmtime::Result<Result<Resource<InBody>, ()>> {
        match self.table.get_mut(&r)?.body.take() {
            Some(b) => Ok(Ok(self.table.push(InBody(b))?)),
            None => Ok(Err(())),
        }
    }
    fn drop(&mut self, r: Resource<InResponse>) -> wasmtime::Result<()> {
        self.table.delete(r)?;
        Ok(())
    }
}

impl h::HostIncomingBody for State {
    fn stream(&mut self, b: Resource<InBody>) -> wasmtime::Result<Result<Resource<Input>, ()>> {
        let id = self.table.get(&b)?.0;
        Ok(Ok(self.table.push(Input::Mem { id, pos: 0 })?))
    }
    fn finish(&mut self, b: Resource<InBody>) -> wasmtime::Result<Resource<FutureTrailers>> {
        self.table.delete(b)?;
        Ok(self.table.push(FutureTrailers)?)
    }
    fn drop(&mut self, b: Resource<InBody>) -> wasmtime::Result<()> {
        self.table.delete(b)?;
        Ok(())
    }
}

impl h::HostFutureTrailers for State {
    fn subscribe(&mut self, _t: Resource<FutureTrailers>) -> wasmtime::Result<Resource<Pollable>> {
        Ok(self.table.push(Pollable::Ready)?)
    }
    fn get(
        &mut self,
        _t: Resource<FutureTrailers>,
    ) -> wasmtime::Result<Option<Result<Result<Option<Resource<Fields>>, ErrorCode>, ()>>> {
        // HTTP/1.1 bodies here carry no trailers.
        Ok(Some(Ok(Ok(None))))
    }
    fn drop(&mut self, t: Resource<FutureTrailers>) -> wasmtime::Result<()> {
        self.table.delete(t)?;
        Ok(())
    }
}

impl h::HostOutgoingResponse for State {
    fn new(&mut self, headers: Resource<Fields>) -> wasmtime::Result<Resource<OutResponse>> {
        let id = self.table.delete(headers)?.id;
        let body = self.new_body(Vec::new());
        Ok(self.table.push(OutResponse {
            status: 200,
            headers: id,
            body,
            body_taken: false,
        })?)
    }
    fn status_code(&mut self, r: Resource<OutResponse>) -> wasmtime::Result<u16> {
        Ok(self.table.get(&r)?.status)
    }
    fn set_status_code(
        &mut self,
        r: Resource<OutResponse>,
        s: u16,
    ) -> wasmtime::Result<Result<(), ()>> {
        if !(100..=999).contains(&s) {
            return Ok(Err(()));
        }
        self.table.get_mut(&r)?.status = s;
        Ok(Ok(()))
    }
    fn headers(&mut self, r: Resource<OutResponse>) -> wasmtime::Result<Resource<Fields>> {
        let id = self.table.get(&r)?.headers;
        Ok(self.table.push(Fields { id, mutable: true })?)
    }
    fn body(
        &mut self,
        r: Resource<OutResponse>,
    ) -> wasmtime::Result<Result<Resource<OutBody>, ()>> {
        let resp = self.table.get_mut(&r)?;
        if resp.body_taken {
            return Ok(Err(()));
        }
        resp.body_taken = true;
        let b = resp.body;
        Ok(Ok(self.table.push(OutBody(b))?))
    }
    fn drop(&mut self, r: Resource<OutResponse>) -> wasmtime::Result<()> {
        self.table.delete(r)?;
        Ok(())
    }
}

impl h::HostOutgoingBody for State {
    fn write(&mut self, b: Resource<OutBody>) -> wasmtime::Result<Result<Resource<Output>, ()>> {
        let id = self.table.get(&b)?.0;
        Ok(Ok(self.table.push(Output::Mem { id })?))
    }
    fn finish(
        &mut self,
        b: Resource<OutBody>,
        trailers: Option<Resource<Fields>>,
    ) -> wasmtime::Result<Result<(), ErrorCode>> {
        self.table.delete(b)?;
        if let Some(t) = trailers {
            self.table.delete(t)?;
        }
        Ok(Ok(()))
    }
    fn drop(&mut self, b: Resource<OutBody>) -> wasmtime::Result<()> {
        self.table.delete(b)?;
        Ok(())
    }
}

impl h::HostFutureIncomingResponse for State {
    fn subscribe(&mut self, _f: Resource<FutureResponse>) -> wasmtime::Result<Resource<Pollable>> {
        // `get` sends the request and waits for the answer.
        Ok(self.table.push(Pollable::Ready)?)
    }
    fn get(
        &mut self,
        f: Resource<FutureResponse>,
    ) -> wasmtime::Result<Option<Result<Result<Resource<InResponse>, ErrorCode>, ()>>> {
        let fut = self.table.get_mut(&f)?;
        if let Some(req) = fut.request.take() {
            let timeout = fut.timeout;
            let answer = self.send(req, timeout);
            self.table.get_mut(&f)?.answer = Some(answer);
        }
        // Taken once; asked again: `Err(())`.
        Ok(match self.table.get_mut(&f)?.answer.take() {
            Some(Ok(r)) => Some(Ok(Ok(self.table.push(r)?))),
            Some(Err(e)) => Some(Ok(Err(e))),
            None => Some(Err(())),
        })
    }
    fn drop(&mut self, f: Resource<FutureResponse>) -> wasmtime::Result<()> {
        self.table.delete(f)?;
        Ok(())
    }
}

impl outgoing_handler::Host for State {
    fn handle(
        &mut self,
        r: Resource<OutRequest>,
        options: Option<Resource<ReqOptions>>,
    ) -> wasmtime::Result<Result<Resource<FutureResponse>, ErrorCode>> {
        let req = self.table.delete(r)?;
        let timeout = match options {
            Some(o) => self.table.delete(o)?.connect,
            None => None,
        };
        if req.authority.is_none() {
            return Ok(Err(ErrorCode::HttpRequestUriInvalid));
        }
        Ok(Ok(self.table.push(FutureResponse {
            request: Some(req),
            timeout,
            answer: None,
        })?))
    }
}

fn method_name(m: &Method) -> &str {
    match m {
        Method::Get => "GET",
        Method::Head => "HEAD",
        Method::Post => "POST",
        Method::Put => "PUT",
        Method::Delete => "DELETE",
        Method::Connect => "CONNECT",
        Method::Options => "OPTIONS",
        Method::Trace => "TRACE",
        Method::Patch => "PATCH",
        Method::Other(s) => s,
    }
}

fn method_of(name: &str) -> Method {
    match name {
        "GET" => Method::Get,
        "HEAD" => Method::Head,
        "POST" => Method::Post,
        "PUT" => Method::Put,
        "DELETE" => Method::Delete,
        "CONNECT" => Method::Connect,
        "OPTIONS" => Method::Options,
        "TRACE" => Method::Trace,
        "PATCH" => Method::Patch,
        other => Method::Other(other.to_string()),
    }
}

/// `host[:port]` (the port: `default` when not given).
fn host_port(authority: &str, default: u16) -> Option<(String, u16)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse().ok()?,
            None => default,
        };
        return Some((host.to_string(), port));
    }
    match authority.rsplit_once(':') {
        Some((h, p)) => Some((h.to_string(), p.parse().ok()?)),
        None => Some((authority.to_string(), default)),
    }
}

/// Header fields: names lowercase, values as sent.
type FieldList = Vec<(String, Vec<u8>)>;

/// An HTTP/1.1 connection being read: what came after the header section is kept.
struct Conn<S: Io> {
    s: S,
    buf: Vec<u8>,
}

/// A connection read and written by `Conn`: plain TCP, or TLS (`https://`).
trait Io {
    /// Up to `buf.len()` bytes; 0 at the end (the peer closed); `Err` if it failed.
    fn get(&mut self, buf: &mut [u8]) -> Result<usize, ()>;
    fn put(&mut self, data: &[u8]) -> Result<(), ()>;
}

impl Io for TcpStream {
    fn get(&mut self, buf: &mut [u8]) -> Result<usize, ()> {
        match self.read(buf) {
            Err(libos::Error::Closed) => Ok(0),
            r => r.map_err(drop),
        }
    }
    fn put(&mut self, data: &[u8]) -> Result<(), ()> {
        self.write_all(data).map_err(drop)
    }
}

impl Io for tls::TlsStream {
    fn get(&mut self, buf: &mut [u8]) -> Result<usize, ()> {
        match self.read(buf) {
            Err(tls::Error::Closed | tls::Error::Net(libos::Error::Closed)) => Ok(0),
            r => r.map_err(drop),
        }
    }
    fn put(&mut self, data: &[u8]) -> Result<(), ()> {
        self.write_all(data).map_err(drop)
    }
}

impl<S: Io> Conn<S> {
    /// The start line and the header fields (names lowercase).
    fn head(&mut self) -> Result<(String, FieldList), ErrorCode> {
        let end = loop {
            if let Some(i) = self.buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i;
            }
            if self.buf.len() > HEAD_MAX {
                return Err(ErrorCode::HttpResponseHeaderSectionSize(None));
            }
            let mut chunk = [0u8; 4096];
            match self.s.get(&mut chunk) {
                Ok(0) => return Err(ErrorCode::HttpResponseIncomplete),
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(_) => return Err(ErrorCode::ConnectionTerminated),
            }
        };
        let head: Vec<u8> = self.buf.drain(..end + 4).collect();
        let text = core::str::from_utf8(&head[..end]).map_err(|_| ErrorCode::HttpProtocolError)?;
        let mut lines = text.split("\r\n");
        let start = lines.next().unwrap_or("").to_string();
        let mut fields = Vec::new();
        for l in lines {
            let (n, v) = l.split_once(':').ok_or(ErrorCode::HttpProtocolError)?;
            fields.push((n.trim().to_ascii_lowercase(), v.trim().as_bytes().to_vec()));
        }
        Ok((start, fields))
    }

    fn more(&mut self) -> Result<bool, ErrorCode> {
        let mut chunk = [0u8; 16 << 10];
        match self.s.get(&mut chunk) {
            Ok(0) => Ok(false),
            Ok(n) => {
                self.buf.extend_from_slice(&chunk[..n]);
                Ok(true)
            }
            Err(_) => Err(ErrorCode::ConnectionTerminated),
        }
    }

    /// The body the header fields announce: a length, chunks, or (`to_close`) all until the end.
    fn body(&mut self, fields: &[(String, Vec<u8>)], to_close: bool) -> Result<Vec<u8>, ErrorCode> {
        let get = |n: &str| fields.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone());
        let chunked =
            get("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().ends_with(b"chunked"));
        if chunked {
            let mut out = Vec::new();
            loop {
                let line = loop {
                    if let Some(i) = self.buf.windows(2).position(|w| w == b"\r\n") {
                        break self.buf.drain(..i + 2).collect::<Vec<u8>>();
                    }
                    if !self.more()? {
                        return Err(ErrorCode::HttpResponseIncomplete);
                    }
                };
                let size = core::str::from_utf8(&line[..line.len() - 2])
                    .ok()
                    .and_then(|s| usize::from_str_radix(s.split(';').next()?.trim(), 16).ok())
                    .ok_or(ErrorCode::HttpProtocolError)?;
                if out.len() + size > BODY_MAX {
                    return Err(ErrorCode::HttpResponseBodySize(None));
                }
                while self.buf.len() < size + 2 {
                    if !self.more()? {
                        return Err(ErrorCode::HttpResponseIncomplete);
                    }
                }
                out.extend(self.buf.drain(..size));
                self.buf.drain(..2);
                if size == 0 {
                    return Ok(out);
                }
            }
        }
        if let Some(len) = get("content-length") {
            let len: usize = core::str::from_utf8(&len)
                .ok()
                .and_then(|s| s.trim().parse().ok())
                .ok_or(ErrorCode::HttpProtocolError)?;
            if len > BODY_MAX {
                return Err(ErrorCode::HttpResponseBodySize(Some(len as u64)));
            }
            while self.buf.len() < len {
                if !self.more()? {
                    return Err(ErrorCode::HttpResponseIncomplete);
                }
            }
            return Ok(self.buf.drain(..len).collect());
        }
        if to_close {
            while self.more()? {
                if self.buf.len() > BODY_MAX {
                    return Err(ErrorCode::HttpResponseBodySize(None));
                }
            }
        }
        Ok(core::mem::take(&mut self.buf))
    }
}

impl State {
    /// Sends `req` and reads the answer (`future-incoming-response.get`).
    fn send(&mut self, req: OutRequest, timeout: Option<u64>) -> Result<InResponse, ErrorCode> {
        let https = match &req.scheme {
            None | Some(Scheme::Http) => false,
            Some(Scheme::Https) => true,
            Some(Scheme::Other(s)) => {
                return Err(ErrorCode::InternalError(Some(alloc::format!(
                    "{s}: only http and https are offered"
                ))));
            }
        };
        let authority = req.authority.clone().unwrap_or_default();
        let (host, port) = host_port(&authority, if https { 443 } else { 80 })
            .ok_or(ErrorCode::HttpRequestUriInvalid)?;
        if !self
            .wasi
            .files
            .grants
            .may_connect(sandbox::Proto::Tcp, &host, port)
        {
            return Err(ErrorCode::HttpRequestDenied);
        }
        let body = core::mem::take(&mut self.http.bodies[req.body]);
        let mut head = alloc::format!(
            "{} {} HTTP/1.1\r\nhost: {authority}\r\n",
            method_name(&req.method),
            req.path.as_deref().unwrap_or("/")
        );
        for (n, v) in &self.http.fields[req.headers] {
            if n != "host" && n != "content-length" {
                head.push_str(&alloc::format!("{n}: {}\r\n", String::from_utf8_lossy(v)));
            }
        }
        if !body.is_empty() || !matches!(req.method, Method::Get | Method::Head) {
            head.push_str(&alloc::format!("content-length: {}\r\n", body.len()));
        }
        head.push_str("connection: close\r\n\r\n");
        let bodyless = matches!(req.method, Method::Head);
        let wait = timeout.map(core::time::Duration::from_nanos);
        let net = |e: libos::Error| match e {
            libos::Error::Refused => ErrorCode::ConnectionRefused,
            libos::Error::TimedOut => ErrorCode::ConnectionTimeout,
            libos::Error::NotFound => ErrorCode::DestinationNotFound,
            _ => ErrorCode::DestinationUnavailable,
        };
        let (status, fields, data) = if https {
            let s = tls::TlsStream::connect(&host, port, &extra_roots(), wait).map_err(
                |e| match e {
                    tls::Error::Net(e) => net(e),
                    e if e.is_certificate() => ErrorCode::TlsCertificateError,
                    _ => ErrorCode::TlsProtocolError,
                },
            )?;
            exchange(Conn { s, buf: Vec::new() }, &head, &body, bodyless)?
        } else {
            let s = TcpStream::connect_host(&host, port, wait).map_err(net)?;
            exchange(Conn { s, buf: Vec::new() }, &head, &body, bodyless)?
        };
        let headers = self.new_fields(fields);
        let body = self.new_body(data);
        Ok(InResponse {
            status,
            headers,
            body: Some(body),
        })
    }
}

/// Sends a request's `head` and `body` on `conn` and reads the answer: its status, header
/// fields and body (none for `bodyless`, a HEAD).
fn exchange<S: Io>(
    mut conn: Conn<S>,
    head: &str,
    body: &[u8],
    bodyless: bool,
) -> Result<(u16, FieldList, Vec<u8>), ErrorCode> {
    conn.s
        .put(head.as_bytes())
        .and_then(|()| conn.s.put(body))
        .map_err(|()| ErrorCode::ConnectionTerminated)?;
    let (start, fields) = conn.head()?;
    let status: u16 = start
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or(ErrorCode::HttpProtocolError)?;
    let data = if bodyless || status == 204 || status == 304 {
        Vec::new()
    } else {
        conn.body(&fields, true)?
    };
    Ok((status, fields, data))
}

/// Certificate authorities trusted beside Mozilla's roots for `https://`: those of
/// `/etc/ssl/ca.pem`, when root owns it and nobody else may write it (as `/etc/aot-keys`).
fn extra_roots() -> Vec<tls::Certificate> {
    const CA: &str = "/etc/ssl/ca.pem";
    match libos::fs::metadata(CA) {
        Ok(m) if m.uid == 0 && m.perm & 0o022 == 0 => libos::fs::read(CA)
            .ok()
            .and_then(|pem| tls::certificates(&pem).ok())
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// The port a served component listens on: its one `listen tcp PORT` rule.
pub fn serve_port(grants: &sandbox::Grants) -> Result<u16, String> {
    let ports: Vec<Option<u16>> = grants
        .net
        .iter()
        .filter_map(|r| match r {
            sandbox::NetRule::Listen(sandbox::Proto::Tcp, p) => Some(*p),
            _ => None,
        })
        .collect();
    match ports[..] {
        [Some(p)] => Ok(p),
        _ => Err(String::from(
            "a wasi:http component is served on the port of its one `listen tcp PORT` rule (--net or the manifest)",
        )),
    }
}

/// One request read from `s`, ready to hand to `handle` in `state`; or the status to answer
/// with (400...), none when the client went away. The connection, to answer on.
pub fn read_request(
    state: &mut State,
    s: TcpStream,
) -> (Result<Resource<InRequest>, Option<u16>>, TcpStream) {
    let mut conn = Conn { s, buf: Vec::new() };
    let r = read_into(state, &mut conn);
    (r, conn.s)
}

fn read_into(
    state: &mut State,
    conn: &mut Conn<TcpStream>,
) -> Result<Resource<InRequest>, Option<u16>> {
    let (start, fields) = conn.head().map_err(|_| None)?;
    let mut words = start.split_whitespace();
    let (Some(method), Some(target), Some(version)) = (words.next(), words.next(), words.next())
    else {
        return Err(Some(400));
    };
    if !version.starts_with("HTTP/1.") || !target.starts_with('/') {
        return Err(Some(400));
    }
    let body = conn.body(&fields, false).map_err(|_| Some(400))?;
    let authority = fields
        .iter()
        .find(|(n, _)| n == "host")
        .map(|(_, v)| String::from_utf8_lossy(v).into_owned());
    let headers = state.new_fields(fields);
    let body = state.new_body(body);
    let req = InRequest {
        method: method_of(method),
        path: Some(target.to_string()),
        authority,
        headers,
        body: Some(body),
    };
    state.table.push(req).map_err(|_| Some(500))
}

pub fn new_outparam(state: &mut State) -> wasmtime::Result<Resource<ResponseOut>> {
    Ok(state.table.push(ResponseOut)?)
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "",
    }
}

/// Writes the answer `handle` left (`response-outparam.set`), or `fallback` when there is none
/// or it was an error; `head`: no body (a HEAD request).
pub fn respond(state: &mut State, s: &mut TcpStream, fallback: u16, head: bool) {
    let (status, fields, body) = match state.http.response.take() {
        Some(Ok((status, f, b))) => (
            status,
            core::mem::take(&mut state.http.fields[f]),
            core::mem::take(&mut state.http.bodies[b]),
        ),
        _ => (fallback, Vec::new(), Vec::from(reason(fallback).as_bytes())),
    };
    let mut text = alloc::format!("HTTP/1.1 {status} {}\r\n", reason(status));
    for (n, v) in &fields {
        if n != "content-length" {
            text.push_str(&alloc::format!("{n}: {}\r\n", String::from_utf8_lossy(v)));
        }
    }
    text.push_str(&alloc::format!(
        "content-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    ));
    let _ = s.write_all(text.as_bytes());
    if !head {
        let _ = s.write_all(&body);
    }
}

/// Whether request `r` is a HEAD (its answer has no body).
pub fn is_head(state: &State, r: &Resource<InRequest>) -> bool {
    state
        .table
        .get(r)
        .is_ok_and(|r| matches!(r.method, Method::Head))
}
