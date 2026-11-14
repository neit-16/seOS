//! Measurements run by `cargo xtask bench` and the tests:
//! a separate binary, so the sample programs in `demo` stay small (each process carries a copy
//! of its image).
#![no_std]
#![no_main]

extern crate alloc;

use libos::{abi, eprintln, println};

libos::entry!(main);

fn main(args: libos::Args) -> i64 {
    match args
        .get(0)
        .map(|a| a.rsplit('/').next().unwrap_or(a))
        .unwrap_or("")
    {
        "mkbig" => mkbig(
            args.get(1).unwrap_or("big.txt"),
            args.get(2).and_then(|m| m.parse().ok()).unwrap_or(10),
        ),
        "pipebench" => pipebench(),
        "netbench" => netbench(),
        "netcrash" => netcrash(),
        "fsbench" => fsbench(),
        "fscrash" => {
            // Test builds only: fs panics on purpose; init starts it again.
            let fs = libos::Handle::from_slot(abi::CAP_FS);
            println!("fscrash: {:?}", fs.control(abi::fs::CRASH, 0));
            0
        }
        "sectest" => sectest(args.get(1)),
        name => {
            eprintln!("bench: unknown program {name}");
            127
        }
    }
}

/// File system speed (it): `ls -l` of 1,000 files, open + read of a cached 4 KB file,
/// and a sequential read of a file larger than the cache. Cleans up after itself.
fn fsbench() -> i64 {
    use libos::fs;
    let run = || -> libos::Result<()> {
        let _ = fs::create_dir("/bench");
        for i in 0..1000 {
            fs::File::create(&alloc::format!("/bench/f{i:04}"))?;
        }
        let start = libos::now();
        let n = fs::read_dir("/bench")?.len();
        let ls = (libos::now() - start).as_micros();
        println!("METRIC fs_ls_1000_us={ls}");
        if n != 1002 {
            eprintln!("fsbench: {n} entries");
        }
        fs::write("/bench/f4k", &[0x5a; 4096])?;
        let mut buf = [0u8; 4096];
        fs::File::open("/bench/f4k")?.read(&mut buf)?;
        let start = libos::now();
        for _ in 0..100 {
            fs::File::open("/bench/f4k")?.read(&mut buf)?;
        }
        println!(
            "METRIC fs_open_read_ns={}",
            (libos::now() - start).as_nanos() / 100
        );
        // 8 MiB: four times the cache, so most of it comes from the disk.
        let chunk = alloc::vec![0xa5u8; 64 << 10];
        let mut f = fs::File::create("/bench/big")?;
        for _ in 0..128 {
            f.write_all(&chunk)?;
        }
        drop(f);
        fs::sync()?;
        let mut f = fs::File::open("/bench/big")?;
        let mut big = alloc::vec![0u8; 64 << 10];
        let start = libos::now();
        let mut total = 0;
        loop {
            let n = f.read(&mut big)?;
            if n == 0 {
                break;
            }
            total += n;
        }
        let us = (libos::now() - start).as_micros().max(1) as usize;
        println!("METRIC fs_read_mbps={}", total / us);
        for i in 0..1000 {
            fs::remove_file(&alloc::format!("/bench/f{i:04}"))?;
        }
        fs::remove_file("/bench/f4k")?;
        fs::remove_file("/bench/big")?;
        fs::remove_dir("/bench")
    };
    match run() {
        Ok(()) => {
            println!("fsbench: done");
            0
        }
        Err(e) => {
            eprintln!("fsbench: {e:?}");
            1
        }
    }
}

/// Writes a text file of `mib` MiB: lines `line N`, every other one ending in ` x`. Prints how
/// many lines contain `x` (for `grep x | wc -l`).
fn mkbig(path: &str, mib: usize) -> i64 {
    use alloc::string::String;
    let run = || -> libos::Result<u64> {
        let mut f = libos::fs::File::create(path)?;
        let (mut chunk, mut total, mut with_x, mut n) = (String::new(), 0, 0u64, 0u64);
        while total < mib << 20 {
            n += 1;
            let line = if n % 2 == 0 {
                with_x += 1;
                alloc::format!("line {n} x\n")
            } else {
                alloc::format!("line {n}\n")
            };
            total += line.len();
            chunk.push_str(&line);
            if chunk.len() >= 60 << 10 {
                f.write_all(chunk.as_bytes())?;
                chunk.clear();
            }
        }
        f.write_all(chunk.as_bytes())?;
        Ok(with_x)
    };
    match run() {
        Ok(x) => {
            println!("mkbig: {mib} MiB, {x} lines with x");
            0
        }
        Err(e) => {
            eprintln!("mkbig: {e:?}");
            1
        }
    }
}

/// it timings: Enter to the first line of `ls` (a `#!/bin/core` stub, cached), and
/// `cat big.txt | grep x | wc -l` on 10 MiB, both through pipes as the shell builds them.
fn pipebench() -> i64 {
    use libos::fs::{self, File};
    use libos::{Command, Stdio};
    let run = || -> libos::Result<()> {
        // Warm the cache: the stub, /bin/core, the directory.
        let (r, w) = fs::pipe()?;
        let pid = Command::new("ls")
            .arg("/")
            .stdout(Stdio::Handle(w.handle()))
            .focus(false)
            .spawn()?;
        drop(w);
        let mut sink = File::open("/").map(drop);
        let _ = &mut sink;
        let mut buf = [0u8; 4096];
        let mut r = r;
        while r.read(&mut buf)? > 0 {}
        libos::wait(pid)?;
        let (mut r, w) = fs::pipe()?;
        let start = libos::now();
        let pid = Command::new("ls")
            .arg("/")
            .stdout(Stdio::Handle(w.handle()))
            .focus(false)
            .spawn()?;
        drop(w);
        let first = r.read(&mut buf)?;
        let us = (libos::now() - start).as_micros();
        while r.read(&mut buf)? > 0 {}
        libos::wait(pid)?;
        if first == 0 {
            eprintln!("pipebench: ls printed nothing");
        }
        println!("METRIC ls_first_line_us={us}");

        if mkbig("/home/pipebench.txt", 10) != 0 {
            return Err(libos::Error::NoSpace);
        }
        let (r1, w1) = fs::pipe()?;
        let (r2, w2) = fs::pipe()?;
        let (mut r3, w3) = fs::pipe()?;
        let start = libos::now();
        let cat = Command::new("cat")
            .arg("/home/pipebench.txt")
            .stdout(Stdio::Handle(w1.handle()))
            .focus(false)
            .spawn()?;
        let grep = Command::new("grep")
            .arg("x")
            .stdin(Stdio::Handle(r1.handle()))
            .stdout(Stdio::Handle(w2.handle()))
            .focus(false)
            .spawn()?;
        let wc = Command::new("wc")
            .arg("-l")
            .stdin(Stdio::Handle(r2.handle()))
            .stdout(Stdio::Handle(w3.handle()))
            .focus(false)
            .spawn()?;
        drop((r1, w1, r2, w2, w3));
        let mut out = alloc::vec::Vec::new();
        loop {
            let n = r3.read(&mut buf)?;
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        for pid in [cat, grep, wc] {
            libos::wait(pid)?;
        }
        let ms = (libos::now() - start).as_millis();
        println!(
            "pipebench: wc -l printed {}",
            core::str::from_utf8(&out).unwrap_or("?").trim()
        );
        println!("METRIC pipe_10mib_ms={ms}");
        fs::remove_file("/home/pipebench.txt")
    };
    match run() {
        Ok(()) => {
            println!("pipebench: done");
            0
        }
        Err(e) => {
            eprintln!("pipebench: {e:?}");
            1
        }
    }
}

/// Security tests, run by an ordinary user (`bob` in the demo): every
/// attempt below must be refused, or the process killed by `init`.
fn sectest(mode: Option<&str>) -> i64 {
    use libos::{Command, Error, Handle, fs};
    // Child modes: touch memory this process has no mapping for; init must kill it.
    match mode {
        Some("uart") => {
            // SAFETY: none; this is where ui maps the PL011, not mapped here.
            return unsafe { core::ptr::read_volatile(abi::UART as *const u32) } as i64;
        }
        Some("nvme") => {
            // SAFETY: none; this is where fs maps the NVMe registers, not mapped here.
            return unsafe { core::ptr::read_volatile(abi::MMIO as *const u32) } as i64;
        }
        _ => {}
    }
    let mut failed = 0;
    let mut check = |what: &str, ok: bool| {
        println!(
            "sectest: {what}: {}",
            if ok { "refused" } else { "ALLOWED" }
        );
        if !ok {
            failed += 1;
        }
    };
    let me = libos::ids();
    check(
        "act as root (this test must run as an ordinary user)",
        me.uid != 0,
    );
    check(
        "power the machine off",
        libos::sys::shutdown() == Error::NotPermitted,
    );
    check(
        "listen on port 80",
        libos::net::TcpListener::bind(80).err() == Some(Error::NotPermitted),
    );
    check(
        "restart a system service",
        libos::sys::restart_service(2) == Err(Error::NotPermitted),
    );
    let denied = |r: libos::Result<()>| r == Err(Error::NotPermitted);
    check(
        "read another user's private file",
        denied(fs::read("/home/alice/secret.txt").map(drop)),
    );
    check("read /etc/users", denied(fs::read("/etc/users").map(drop)));
    check(
        "write a system program",
        denied(fs::File::create("/bin/core").map(drop)),
    );
    check(
        "chmod another user's file",
        denied(fs::chmod("/home/alice/secret.txt", 0o666)),
    );
    check("chown a file", denied(fs::chown("/home/bob", 0, 0)));
    // Forged requests: handle numbers of other clients' files. The badge says who we are, so
    // fs only looks in our own table.
    let fsh = Handle::from_slot(abi::CAP_FS);
    let forged = (1..=256u64).all(|h| fsh.call(ipc::Op::Read, h, 0, 16) == Err(Error::BadHandle));
    check("use other clients' handle numbers", forged);
    let guessed =
        (1..64u64).all(|t| fsh.control(abi::fs::REDEEM, t * 0x9e37_79b9) == Err(Error::NotFound));
    check("redeem guessed handle tokens", guessed);
    // Process control: another user's processes and root's identity.
    let mut procs = [abi::ProcInfo::default(); 64];
    let n = libos::sys::ps(&mut procs).unwrap_or(0);
    let root_programs: alloc::vec::Vec<u64> = procs[..n]
        .iter()
        .filter(|p| p.uid == 0 && p.state != abi::state::SERVER)
        .map(|p| p.pid)
        .collect();
    check(
        "kill a root program (login)",
        !root_programs.is_empty()
            && root_programs
                .iter()
                .all(|&pid| libos::sys::kill(pid).is_err()),
    );
    check("kill a system server", libos::sys::kill(1).is_err());
    check(
        "start a program as root",
        Command::new("whoami").user(0, 0).spawn() == Err(Error::NotPermitted),
    );
    // Memory: device registers and data pages (W^X).
    for (what, args) in [
        ("read the UART's registers", &["uart"][..]),
        ("read the disk's registers", &["nvme"][..]),
    ] {
        let killed = Command::new("sectest")
            .args(args)
            .focus(false)
            .spawn()
            .and_then(libos::wait)
            == Ok(abi::init::KILLED);
        check(what, killed);
    }
    let killed = Command::new("wx")
        .focus(false)
        .spawn()
        .and_then(libos::wait)
        == Ok(abi::init::KILLED);
    check("execute a data page", killed);
    if failed == 0 {
        println!("SECURITY TESTS: PASS");
        0
    } else {
        println!("SECURITY TESTS: FAIL ({failed})");
        1
    }
}

/// it speed budgets: round trip to the NAT gateway (10 pings, median) and TCP download
/// from the test host (`xtask` serves `GET /bytes/<n>` on port 18081, which the NAT's
/// 10.0.2.2 reaches).
fn netbench() -> i64 {
    use core::net::{Ipv4Addr, SocketAddrV4};
    use libos::net::TcpStream;
    let gateway = Ipv4Addr::new(10, 0, 2, 2);
    let mut rtts: alloc::vec::Vec<u64> = (1..=10)
        .filter_map(|seq| libos::sys::ping(gateway, seq).ok())
        .map(|t| t.as_micros() as u64)
        .collect();
    rtts.sort_unstable();
    if let Some(&median) = rtts.get(rtts.len() / 2) {
        println!("METRIC ping_gateway_us={median}");
    }
    let run = || -> libos::Result<(u64, u64)> {
        const BYTES: u64 = 32 << 20;
        let start = libos::now();
        let mut s = TcpStream::connect(SocketAddrV4::new(gateway, 18081), None)?;
        let request = alloc::format!("GET /bytes/{BYTES} HTTP/1.1\r\nHost: host\r\n\r\n");
        s.write_all(request.as_bytes())?;
        let mut buf = alloc::vec![0u8; abi::SHM_NET_SIZE];
        let mut total = 0u64;
        loop {
            let n = s.read(&mut buf)?;
            if n == 0 {
                break;
            }
            total += n as u64;
        }
        Ok((total, (libos::now() - start).as_micros() as u64))
    };
    match run() {
        Ok((bytes, us)) => {
            let mbps = bytes * 1_000_000 / us.max(1) / (1 << 20);
            println!("METRIC net_tcp_mbps={mbps}");
            println!("netbench: {bytes} bytes in {} ms: done", us / 1000);
            0
        }
        Err(e) => {
            eprintln!("netbench: {e:?}");
            1
        }
    }
}

/// the network service ends while a connection is open (root: `svc restart net`).
/// The connection must fail with an error, not hang, and the network must come back.
fn netcrash() -> i64 {
    use core::net::{Ipv4Addr, SocketAddrV4};
    use libos::net::TcpStream;
    let gateway = Ipv4Addr::new(10, 0, 2, 2);
    let run = || -> libos::Result<u64> {
        let mut s = TcpStream::connect(SocketAddrV4::new(gateway, 18081), None)?;
        s.write_all(b"GET /bytes/4194304 HTTP/1.1\r\nHost: host\r\n\r\n")?;
        let mut buf = [0u8; 4096];
        s.read(&mut buf)?;
        let mut list = [abi::ServiceInfo::default(); 8];
        let n = libos::sys::services(&mut list)?;
        let net = list[..n]
            .iter()
            .position(|s| s.name.starts_with(b"net\0"))
            .ok_or(libos::Error::NotFound)?;
        libos::sys::restart_service(net)?;
        match s.read(&mut buf) {
            Ok(n) => println!("netcrash: the open connection still read {n} bytes"),
            Err(e) => println!("netcrash: the open connection got an error ({e:?})"),
        }
        let start = libos::now();
        for seq in 1..=50 {
            if libos::sys::ping(gateway, seq).is_ok() {
                return Ok((libos::now() - start).as_millis() as u64);
            }
            let _ = libos::sleep(core::time::Duration::from_millis(100));
        }
        Err(libos::Error::TimedOut)
    };
    match run() {
        Ok(ms) => {
            println!("netcrash: network back after {ms} ms");
            0
        }
        Err(e) => {
            eprintln!("netcrash: {e:?}");
            1
        }
    }
}
