//! `netprobe` tries to listen and to connect with nothing given: both must fail
//! with EACCES (2). `netprobe get HOST PORT` (given `--net 'connect tcp HOST:PORT'`) prints
//! the answer to `GET /`.
use std::io::{Read, Write};
use std::os::fd::FromRawFd;

#[link(wasm_import_module = "seos")]
unsafe extern "C" {
    fn listen(port: u32, fd: *mut u32) -> u16;
    fn connect(host: *const u8, len: u32, port: u32, fd: *mut u32) -> u16;
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut fd = 0;
    if let [_, get, host, port] = &args[..]
        && get == "get"
    {
        let port: u32 = port.parse().expect("port");
        // SAFETY: `host` and `fd` are valid for the call.
        let e = unsafe { connect(host.as_ptr(), host.len() as u32, port, &mut fd) };
        if e != 0 {
            println!("netprobe: connect {e}");
            std::process::exit(1);
        }
        // SAFETY: the descriptor is ours alone.
        let mut s = unsafe { std::net::TcpStream::from_raw_fd(fd as i32) };
        write!(s, "GET / HTTP/1.0\r\nHost: {host}\r\n\r\n").unwrap();
        let mut answer = String::new();
        s.read_to_string(&mut answer).unwrap();
        print!("{answer}");
        println!("\nnetprobe: got {} bytes", answer.len());
        return;
    }
    // SAFETY: as above.
    let l = unsafe { listen(8080, &mut fd) };
    let host = "example.com";
    let c = unsafe { connect(host.as_ptr(), host.len() as u32, 443, &mut fd) };
    println!("netprobe: listen {l}, connect {c}");
    if l == 2 && c == 2 {
        println!("netprobe: no network");
    }
}
