//! A small web server: `run web.wasm [port]` (80 by default). Serves the files of the
//! directory it is given as `/www`, and `/bytes/N` (N bytes, for measuring).
use std::io::{BufRead, BufReader, Write};

fn main() {
    let port = std::env::args()
        .nth(1)
        .and_then(|p| p.parse().ok())
        .unwrap_or(80);
    let listener = match seos::listen(port) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("web: cannot listen on {port}: {e}");
            std::process::exit(1);
        }
    };
    println!("web: serving on port {port}");
    for conn in listener.incoming() {
        let Ok(mut conn) = conn else { continue };
        let mut line = String::new();
        if BufReader::new(&conn).read_line(&mut line).is_err() {
            continue;
        }
        let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
        // `/bytes/N` is sent in 64 KiB pieces: N may be more than the module's memory.
        if let Some(n) = path
            .strip_prefix("/bytes/")
            .and_then(|n| n.parse::<usize>().ok())
        {
            let piece = [b'x'; 64 << 10];
            let head =
                format!("HTTP/1.0 200 OK\r\nContent-Length: {n}\r\nConnection: close\r\n\r\n");
            let _ = conn.write_all(head.as_bytes()).and_then(|()| {
                (0..n)
                    .step_by(piece.len())
                    .try_for_each(|at| conn.write_all(&piece[..(n - at).min(piece.len())]))
            });
            continue;
        }
        let (status, body) = respond(&path);
        let head = format!(
            "HTTP/1.0 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = conn
            .write_all(head.as_bytes())
            .and_then(|()| conn.write_all(&body));
    }
}

fn respond(path: &str) -> (&'static str, Vec<u8>) {
    let file = if path == "/" {
        "/www/index.html".to_string()
    } else {
        format!("/www{path}")
    };
    match std::fs::read(&file) {
        Ok(data) => ("200 OK", data),
        Err(_) if path == "/" => (
            "200 OK",
            b"<!doctype html><title>seOS</title><h1>Hello from WebAssembly on seOS</h1>\n".to_vec(),
        ),
        Err(_) => ("404 Not Found", b"not found\n".to_vec()),
    }
}
