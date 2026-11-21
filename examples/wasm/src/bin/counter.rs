//! An HTTP hit counter: `run counter.wasm [port]` (8081 by default). Each request adds one to
//! `/data/hits` (in the directory it is given) and answers the count.
use std::io::{BufRead, BufReader, Write};

fn main() {
    let port = std::env::args()
        .nth(1)
        .and_then(|p| p.parse().ok())
        .unwrap_or(8081);
    let listener = seos::listen(port).unwrap_or_else(|e| {
        eprintln!("counter: cannot listen on {port}: {e}");
        std::process::exit(1);
    });
    println!("counter: counting on port {port}");
    for conn in listener.incoming() {
        let Ok(mut conn) = conn else { continue };
        let mut line = String::new();
        let _ = BufReader::new(&conn).read_line(&mut line);
        let hits: u64 = std::fs::read_to_string("/data/hits")
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0)
            + 1;
        let _ = std::fs::write("/data/hits", format!("{hits}\n"));
        let body = format!("hits: {hits}\n");
        let _ = write!(
            conn,
            "HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
    }
}
