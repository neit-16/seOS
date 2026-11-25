//! A WASI 0.2 HTTP component (`wasi:http/incoming-handler`), served by seOS's `/bin/aot`:
//! - `GET /`: a greeting;
//! - `GET /echo...`: the method, path and headers it was sent;
//! - `GET /proxy/HOST:PORT`: fetches `http://HOST:PORT/` through `wasi:http/outgoing-handler`
//!   (a `net` rule `connect tcp HOST:PORT` must allow it) and says what came back;
//!   `/proxy-https/HOST:PORT` the same over `https://`.
use wasi::exports::http::incoming_handler::Guest;
use wasi::http::outgoing_handler;
use wasi::http::types::{
    Fields, IncomingRequest, Method, OutgoingBody, OutgoingRequest, OutgoingResponse,
    ResponseOutparam, Scheme,
};

struct HelloHttp;

wasi::http::proxy::export!(HelloHttp);

impl Guest for HelloHttp {
    fn handle(request: IncomingRequest, out: ResponseOutparam) {
        let path = request.path_with_query().unwrap_or_default();
        let (status, text) = match (request.method(), path.as_str()) {
            (Method::Get, "/") => (200, String::from("Hello from a WASI 0.2 component on seOS\n")),
            (Method::Get, p) if p.starts_with("/proxy/") || p.starts_with("/proxy-https/") => {
                let https = p.starts_with("/proxy-https/");
                let to = p.split_once('/').map_or("", |x| x.1).split_once('/').map_or("", |x| x.1);
                match fetch(if https { Scheme::Https } else { Scheme::Http }, to, "/") {
                    Ok((status, n)) => (200, format!("proxy: {to} answered {status} with {n} bytes\n")),
                    Err(e) => (502, format!("proxy: {to}: {e}\n")),
                }
            }
            (m, p) if p.starts_with("/echo") => {
                let mut t = format!("{m:?} {p}\n");
                for (k, v) in request.headers().entries() {
                    t.push_str(&format!("{k}: {}\n", String::from_utf8_lossy(&v)));
                }
                (200, t)
            }
            _ => (404, String::from("not found\n")),
        };
        let headers = Fields::from_list(&[("content-type".into(), b"text/plain".to_vec())]).unwrap();
        let resp = OutgoingResponse::new(headers);
        resp.set_status_code(status).unwrap();
        let body = resp.body().unwrap();
        ResponseOutparam::set(out, Ok(resp));
        let stream = body.write().unwrap();
        stream.blocking_write_and_flush(text.as_bytes()).unwrap();
        drop(stream);
        OutgoingBody::finish(body, None).unwrap();
    }
}

/// GET `path` from `authority`: the status and the body's length.
fn fetch(scheme: Scheme, authority: &str, path: &str) -> Result<(u16, usize), String> {
    let req = OutgoingRequest::new(Fields::new());
    req.set_scheme(Some(&scheme)).unwrap();
    req.set_authority(Some(authority)).unwrap();
    req.set_path_with_query(Some(path)).unwrap();
    let future = outgoing_handler::handle(req, None).map_err(|e| format!("{e:?}"))?;
    future.subscribe().block();
    let resp = future.get().ok_or("no answer")?.map_err(|()| "taken")?.map_err(|e| format!("{e:?}"))?;
    let status = resp.status();
    let body = resp.consume().map_err(|()| "no body")?;
    let stream = body.stream().map_err(|()| "no stream")?;
    let mut n = 0;
    while let Ok(chunk) = stream.blocking_read(64 << 10) {
        n += chunk.len();
    }
    Ok((status, n))
}
