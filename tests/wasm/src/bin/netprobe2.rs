//! ADR-43: `wasi:sockets` for a WASI Preview 2 component (built for wasm32-wasip2,
//! so std's sockets and name lookup go through it). `none`: with no `net` rule nothing works.
//! `loop PORT`: with `listen tcp|udp PORT` and `connect tcp|udp localhost:PORT`, a TCP
//! connection and a UDP datagram to itself; looking up a name no rule names is refused.
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs, UdpSocket};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("none") => {
            let blocked = TcpStream::connect("127.0.0.1:80").is_err()
                && TcpListener::bind("0.0.0.0:5600").is_err()
                && UdpSocket::bind("0.0.0.0:5601").is_err()
                && ("localhost", 80).to_socket_addrs().is_err();
            println!("netprobe2: {}", if blocked { "no network" } else { "ESCAPED" });
        }
        Some("loop") => {
            let port: u16 = args[2].parse().unwrap();
            let l = TcpListener::bind(("0.0.0.0", port)).expect("listen");
            let mut c = TcpStream::connect(("localhost", port)).expect("connect");
            let (mut a, _) = l.accept().expect("accept");
            c.write_all(b"ping").unwrap();
            let mut buf = [0u8; 4];
            a.read_exact(&mut buf).unwrap();
            a.write_all(b"pong").unwrap();
            let mut back = [0u8; 4];
            c.read_exact(&mut back).unwrap();
            println!("tcp: {}", if &buf == b"ping" && &back == b"pong" { "ok" } else { "FAILED" });
            let u = UdpSocket::bind(("0.0.0.0", port + 1)).expect("udp bind");
            let s = UdpSocket::bind("0.0.0.0:0").expect("udp client");
            s.send_to(b"datagram", ("localhost", port + 1)).expect("udp send");
            let mut d = [0u8; 16];
            let (n, _) = u.recv_from(&mut d).expect("udp recv");
            println!("udp: {}", if &d[..n] == b"datagram" { "ok" } else { "FAILED" });
            let other = TcpStream::connect(("localhost", port + 2)).is_err();
            println!("other port: {}", if other { "blocked" } else { "ESCAPED" });
            let lookup = ("example.com", 80).to_socket_addrs().is_err();
            println!("lookup of another name: {}", if lookup { "blocked" } else { "ESCAPED" });
        }
        _ => println!("usage: netprobe2 none | loop PORT"),
    }
}
