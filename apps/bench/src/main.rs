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
        // `netbench --plugin NAME plugin.wasm`: TCP with a packet-filter plugin.
        "netbench" if args.get(1) == Some("--plugin") => {
            netplugin(args.get(2).unwrap_or("plugin"), args.get(3).unwrap_or(""))
        }
        "netbench" => netbench(),
        "netcrash" => netcrash(),
        "nettest" => nettest(),
        "ptytest" => ptytest(),
        "fsbench" => fsbench(),
        "cpubench" => cpubench(args.get(1).unwrap_or("")),
        "fscrash" => {
            // Test builds only: fs panics on purpose; init starts it again.
            let fs = libos::Handle::from_slot(abi::CAP_FS);
            println!("fscrash: {:?}", fs.control(abi::fs::CRASH, 0));
            0
        }
        "blkcrash" => blkcrash(),
        "fsload" => fsload(args.get(1).and_then(|n| n.parse().ok()).unwrap_or(10)),
        "usbtest" => usbtest(),
        "grab" => grab(args.get(1).unwrap_or("")),
        "shrink" => shrink(),
        "membench" => membench(),
        "ipcload" if args.get(1) == Some("worker") => {
            ipcload_worker(args.get(2).and_then(|n| n.parse().ok()).unwrap_or(1000))
        }
        "ipcload" => ipcload(),
        "sectest" => sectest(args.get(1)),
        "timers" => timers(args.get(1).and_then(|n| n.parse().ok()).unwrap_or(60)),
        "stress" => stress(args.get(1).and_then(|n| n.parse().ok()).unwrap_or(1)),
        "soak" => soak(
            args.get(1).and_then(|n| n.parse().ok()).unwrap_or(60),
            args.get(2).and_then(|n| n.parse().ok()).unwrap_or(1),
            args.get(3).and_then(Chaos::parse),
        ),
        "fuzz" => fuzz(
            args.get(1).unwrap_or(""),
            args.get(2).and_then(|n| n.parse().ok()).unwrap_or(60),
            args.get(3).and_then(|n| n.parse().ok()).unwrap_or(1),
            args.get(4).and_then(|n| n.parse().ok()),
        ),
        name => {
            eprintln!("bench: unknown program {name}");
            127
        }
    }
}

/// CPU benchmarks: `crates/cpubench` as native code. `cpu.wasm` (tests/wasm) is the
/// same source as a WebAssembly module; `cargo xtask bench` runs both and records the ratio.
fn cpubench(only: &str) -> i64 {
    let now = || libos::now().as_micros() as u64;
    if cpubench::run("native", only, now, |a| libos::print!("{a}")) {
        0
    } else {
        eprintln!("cpubench: no kernel {only}");
        2
    }
}

/// File system speed (it): `ls -l` of 1,000 files, open + read of a cached 4 KB file,
/// and a sequential read of a file larger than the cache. Cleans up after itself.
/// `blk` crashes while a 10 MiB file is written, and again
/// while it is read back from the disk; the file must come back whole, with no error seen here.
/// ADR-49: a stand-in class driver on USB pipes. Lists the devices; `usb`'s own
/// keyboard is refused. On a mass storage device (QEMU's `usb-storage`), over bulk-only
/// transport: an IN with no command stalls, and clearing the halt recovers; SCSI INQUIRY; 64 KiB
/// of the stick in one transfer (its image holds byte `i % 251` at offset `i`). On a device
/// whose interrupt endpoint never has data (QEMU's `usb-net`): a timeout, twice.
fn usbtest() -> i64 {
    use core::time::Duration;
    use libos::usb;
    let second = Some(Duration::from_secs(1));
    if let Err(e) = usb::connect() {
        println!("usbtest: connect: {e:?}");
        return 1;
    }
    let devices = match usb::list() {
        Ok(d) => d,
        Err(e) => {
            println!("usbtest: list: {e:?}");
            return 1;
        }
    };
    for d in &devices {
        let (c, s, p) = d.class;
        println!(
            "usbtest: slot {} port {} class {c:02x}:{s:02x}:{p:02x} {:04x}:{:04x}, {} endpoints",
            d.slot, d.port, d.vendor, d.product, d.endpoint_count
        );
    }
    if let Some(k) = devices.iter().find(|d| d.class.0 == 3) {
        let r = usb::receive(k.slot, 0x81, &mut [0; 8], second);
        println!("usbtest: a HID device's endpoint: {:?}", r.map(drop));
    }
    let endpoint = |d: &usb::Device, kind: u8, input: bool| {
        d.endpoints[..d.endpoint_count]
            .iter()
            .find(|e| e.1 & 3 == kind && (e.0 & 0x80 != 0) == input)
            .map(|e| e.0)
    };
    let Some(d) = devices.iter().find(|d| d.class == (8, 6, 0x50)) else {
        println!("usbtest: no mass storage device (bulk-only SCSI)");
        return 1;
    };
    let (Some(bulk_in), Some(bulk_out)) = (endpoint(d, 2, true), endpoint(d, 2, false)) else {
        println!("usbtest: no bulk endpoints");
        return 1;
    };
    // An IN before any command: the device stalls; once cleared, it takes commands again.
    let r = usb::receive(d.slot, bulk_in, &mut [0; 13], second);
    println!("usbtest: IN without a command: {:?}", r.map(drop));
    println!(
        "usbtest: clear halt: {:?}",
        usb::clear_halt(d.slot, bulk_in)
    );
    // Bulk-only transport: the command block (CBW), the data, the status (CSW).
    let scsi = |tag: u32, cb: &[u8], data: &mut [u8]| -> libos::Result<(usize, u8)> {
        let mut cbw = [0u8; 31];
        cbw[..4].copy_from_slice(b"USBC");
        cbw[4..8].copy_from_slice(&tag.to_le_bytes());
        cbw[8..12].copy_from_slice(&(data.len() as u32).to_le_bytes());
        cbw[12] = 0x80; // data in
        cbw[14] = cb.len() as u8;
        cbw[15..15 + cb.len()].copy_from_slice(cb);
        let mut csw = [0u8; 13];
        let step = |what: &str, e: libos::Error| {
            println!("usbtest: {what}: {e:?}");
            e
        };
        usb::send(d.slot, bulk_out, &cbw, second).map_err(|e| step("command block", e))?;
        // No data phase when the command moves none (bulk-only transport §5.1).
        let n = match data.is_empty() {
            true => 0,
            false => usb::receive(d.slot, bulk_in, data, second).map_err(|e| step("data", e))?,
        };
        let m = usb::receive(d.slot, bulk_in, &mut csw, second).map_err(|e| step("status", e))?;
        if m != 13 || &csw[..4] != b"USBS" || csw[4..8] != tag.to_le_bytes() {
            return Err(libos::Error::BadRequest);
        }
        Ok((n, csw[12]))
    };
    fn text(b: &[u8]) -> &str {
        core::str::from_utf8(b).unwrap_or("?").trim_end()
    }
    let mut inquiry = [0u8; 36];
    match scsi(0x35, &[0x12, 0, 0, 0, 36, 0], &mut inquiry) {
        Ok((n, status)) => println!(
            "usbtest: INQUIRY: {} {} {} ({n} bytes), status {status}",
            text(&inquiry[8..16]),
            text(&inquiry[16..32]),
            text(&inquiry[32..36])
        ),
        Err(e) => {
            println!("usbtest: INQUIRY failed: {e:?}");
            return 1;
        }
    }
    // READ(10): 128 blocks of 512 bytes from block 0, in one transfer of 64 KiB. The first
    // command after a reset gets CHECK CONDITION (unit attention): REQUEST SENSE, then again.
    let mut data = alloc::vec![0u8; 64 << 10];
    let read = [0x28, 0, 0, 0, 0, 0, 0, 0, 128, 0];
    let mut result = scsi(0x36, &read, &mut data);
    for tag in 0x40..0x42 {
        if !matches!(result, Ok((_, 1))) {
            break;
        }
        let mut sense = [0u8; 18];
        let _ = scsi(tag, &[0x03, 0, 0, 0, 18, 0], &mut sense);
        println!(
            "usbtest: READ(10): check condition, sense key {:x}, code {:02x}",
            sense[2] & 0xf,
            sense[12]
        );
        result = scsi(tag + 0x10, &read, &mut data);
    }
    match result {
        Ok((n, 0)) => {
            let ok = n == data.len() && data.iter().enumerate().all(|(i, &b)| b == (i % 251) as u8);
            println!(
                "usbtest: READ(10): {n} bytes in one transfer, pattern {}",
                if ok { "ok" } else { "wrong" }
            );
            if !ok {
                return 1;
            }
        }
        other => {
            println!("usbtest: READ(10) failed: {other:?}");
            return 1;
        }
    }
    // Nothing ever comes on usb-net's status endpoint: the transfer is cancelled at the
    // timeout, and the endpoint takes the next one.
    let Some((n, int_in)) = devices.iter().find_map(|n| {
        endpoint(n, 3, true)
            .filter(|_| n.class.0 != 3)
            .map(|e| (n, e))
    }) else {
        println!("usbtest: no interrupt endpoint to time out on");
        return 1;
    };
    let short = Some(Duration::from_millis(200));
    let t0 = libos::now();
    let a = usb::receive(n.slot, int_in, &mut [0; 8], short).map(drop);
    let b = usb::receive(n.slot, int_in, &mut [0; 8], short).map(drop);
    let ms = (libos::now() - t0).as_millis();
    println!("usbtest: interrupt IN with nothing to send: {a:?}, {b:?} ({ms} ms)");
    0
}

/// ADR-52: `secs` seconds of file system churn under `/root/load` (files made,
/// written, renamed, truncated, removed; directories made and removed): what a power cut
/// interrupts in the journal test. Says `fsload: running` once started.
fn fsload(secs: u64) -> i64 {
    use libos::fs;
    let _ = fs::create_dir("/root/load");
    libos::println!("fsload: running");
    let end = libos::now() + core::time::Duration::from_secs(secs);
    let mut x: u64 = 0x2545_f491_4f6c_dd1d;
    let mut rounds = 0u64;
    while libos::now() < end {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let (a, b) = (x % 64, (x >> 8) % 64);
        let path = |n: u64| alloc::format!("/root/load/f{n}");
        let _ = match x >> 60 {
            0..=5 => {
                let len = 512 + (x >> 20) as usize % 40_000;
                fs::write(&path(a), &alloc::vec![(x >> 24) as u8; len])
            }
            6..=8 => fs::rename(&path(a), &path(b)),
            9..=10 => fs::File::open(&path(a)).and_then(|mut f| f.set_len((x >> 30) % 9000)),
            11..=12 => fs::remove_file(&path(a)),
            13 => fs::create_dir(&alloc::format!("/root/load/d{}", a % 8)),
            _ => fs::remove_dir(&alloc::format!("/root/load/d{}", a % 8)),
        };
        rounds += 1;
    }
    libos::println!("fsload: {rounds} operations");
    0
}

fn blkcrash() -> i64 {
    use libos::fs;
    const LEN: usize = 10 << 20;
    const CHUNK: usize = 64 << 10;
    let byte = |i: usize| (i ^ (i >> 11) ^ (i >> 19)) as u8;
    let crash = || libos::Handle::from_slot(abi::CAP_FS).control(abi::fs::BLK_CRASH, 0);
    let run = || -> libos::Result<()> {
        let mut buf = alloc::vec![0u8; CHUNK];
        let mut f = fs::File::create("/blkcrash")?;
        for off in (0..LEN).step_by(CHUNK) {
            if off == LEN / 2 {
                crash()?;
            }
            for (k, b) in buf.iter_mut().enumerate() {
                *b = byte(off + k);
            }
            f.write_all(&buf)?;
        }
        drop(f);
        fs::sync()?;
        // The cache holds the file's end: its start comes from the disk.
        let mut f = fs::File::open("/blkcrash")?;
        let mut off = 0;
        loop {
            if off == 1 << 20 {
                crash()?;
            }
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            if let Some(k) = (0..n).find(|&k| buf[k] != byte(off + k)) {
                eprintln!("blkcrash: byte {} differs", off + k);
                return Err(libos::Error::BadRequest);
            }
            off += n;
        }
        if off != LEN {
            eprintln!("blkcrash: read {off} bytes of {LEN}");
            return Err(libos::Error::BadRequest);
        }
        fs::remove_file("/blkcrash")
    };
    match run() {
        Ok(()) => {
            println!("blkcrash: 10 MiB written and read back through 2 blk crashes: ok");
            0
        }
        Err(e) => {
            eprintln!("blkcrash: {e:?}");
            1
        }
    }
}

fn fsbench() -> i64 {
    use libos::fs;
    let run = || -> libos::Result<()> {
        let _ = fs::create_dir("/bench");
        // metadata through the journal (each block written twice), synced.
        let start = libos::now();
        for i in 0..1000 {
            fs::File::create(&alloc::format!("/bench/f{i:04}"))?;
        }
        fs::sync()?;
        println!(
            "METRIC fs_create_1000_us={}",
            (libos::now() - start).as_micros()
        );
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
        let start = libos::now();
        let mut f = fs::File::create("/bench/big")?;
        for _ in 0..128 {
            f.write_all(&chunk)?;
        }
        drop(f);
        fs::sync()?;
        let us = (libos::now() - start).as_micros().max(1) as usize;
        println!("METRIC fs_write_mbps={}", (128 << 16) / us);
        let mut big = alloc::vec![0u8; 64 << 10];
        let start = libos::now();
        let mut total = 0;
        // four passes, 32 MiB. One pass took about 4 ms, short enough that the
        // host's state (QEMU reads from macOS's page cache) moved the result by 8 %.
        for _ in 0..4 {
            let mut f = fs::File::open("/bench/big")?;
            loop {
                let n = f.read(&mut big)?;
                if n == 0 {
                    break;
                }
                total += n;
            }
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
/// A module compiled and signed for `/bin/aot` on test disks (ADR-42).
const SIGNED: &str = "/usr/share/wasm/hello.aot";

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
        // ADR-42: run code in a code region that was never sealed (`ret`).
        Some("code-exec") => {
            let Ok(r) = libos::code_region(4096) else {
                return 2;
            };
            r[..4].copy_from_slice(&0xd65f_03c0u32.to_le_bytes());
            // SAFETY: none; the page is not executable, so this must fault.
            let f: extern "C" fn() = unsafe { core::mem::transmute(r.as_ptr()) };
            f();
            return 0;
        }
        // Write into signed code once init has sealed it.
        Some("code-write") => {
            let aot = fs::read(SIGNED).unwrap_or_default();
            let Ok(r) = libos::code_region(aot.len()) else {
                return 2;
            };
            r.copy_from_slice(&aot);
            if libos::seal_code().is_err() {
                return 3;
            }
            // SAFETY: none; the region is read-only now, so this must fault.
            unsafe { core::ptr::write_volatile(abi::CODE as *mut u8, 0) };
            return 0;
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
    // `sectest code`: the compiled-code checks alone (any user; the others need a non-root one).
    if mode != Some("code") {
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
            "change the screen size",
            libos::gfx::set_mode(800, 600) == Err(Error::NotPermitted),
        );
        check(
            "take the desktop (only the session login started may)",
            libos::gfx::desktop("bob", &[]) == Err(Error::NotPermitted),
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
        let forged =
            (1..=256u64).all(|h| fsh.call(ipc::Op::Read, h, 0, 16) == Err(Error::BadHandle));
        check("use other clients' handle numbers", forged);
        let guessed = (1..64u64)
            .all(|t| fsh.control(abi::fs::REDEEM, t * 0x9e37_79b9) == Err(Error::NotFound));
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
    }
    // ADR-42: compiled modules. Only signed bytes may become executable.
    match fs::read(SIGNED) {
        Ok(aot) => {
            let seal = |bytes: &[u8]| -> libos::Result<usize> {
                let r = libos::code_region(bytes.len())?;
                r.copy_from_slice(bytes);
                libos::seal_code()
            };
            let changed = |at: usize, xor: u8| {
                let mut f = aot.clone();
                f[at] ^= xor;
                f
            };
            // 40..104: the signature; past 4096: the compiled module.
            check(
                "seal compiled code with a forged signature",
                seal(&changed(60, 0xff)) == Err(Error::NotPermitted),
            );
            check(
                "seal compiled code changed after signing",
                seal(&changed(4096 + 100, 1)) == Err(Error::NotPermitted),
            );
            let mut extra = aot.clone();
            extra.extend_from_slice(&0xd65f_03c0u32.to_le_bytes());
            check(
                "seal unsigned code after signed code",
                seal(&extra) == Err(Error::BadRequest),
            );
            for (what, mode) in [
                ("write signed code once sealed", "code-write"),
                ("execute code it has not sealed", "code-exec"),
            ] {
                let killed = Command::new("sectest")
                    .args(&[mode])
                    .focus(false)
                    .spawn()
                    .and_then(libos::wait)
                    == Ok(abi::init::KILLED);
                check(what, killed);
            }
            // The real file must still seal, or the refusals above prove nothing.
            let sealed = seal(&aot).is_ok();
            println!(
                "sectest: seal signed code: {}",
                if sealed { "ok" } else { "FAILED" }
            );
            if !sealed {
                failed += 1;
            }
        }
        Err(_) => println!("sectest: no {SIGNED}: compiled-code checks skipped"),
    }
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
/// A 32 MiB download from the test host (`xtask`'s `GET /bytes/<n>` on 10.0.2.2:18081): the
/// bytes and the µs it took.
fn tcp_download() -> libos::Result<(u64, u64)> {
    use core::net::{Ipv4Addr, SocketAddrV4};
    use libos::net::TcpStream;
    const BYTES: u64 = 32 << 20;
    let start = libos::now();
    let mut s = TcpStream::connect(
        SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 2), 18081).into(),
        None,
    )?;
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
}

/// ADR-44: the TCP download without a plugin, then with `plugin` loaded
/// (`fw plugin load`), the faster of two each: `net_tcp_plugin_<name>_mbps` and how much
/// slower, `net_plugin_slowdown_<name>_pct` (the plan: at most 30 %).
fn netplugin(name: &str, plugin: &str) -> i64 {
    let mbps = |(bytes, us): (u64, u64)| bytes * 1_000_000 / us.max(1) / (1 << 20);
    let best = || (0..2).filter_map(|_| tcp_download().ok()).map(mbps).max();
    let fw = |args: &[&str]| {
        libos::Command::new("fw")
            .args(args)
            .focus(false)
            .spawn()
            .and_then(libos::wait)
    };
    let Some(plain) = best() else {
        eprintln!("netbench: no download");
        return 1;
    };
    if fw(&["plugin", "load", plugin]) != Ok(0) {
        eprintln!("netbench: {plugin} did not load");
        return 1;
    }
    let with = best();
    let _ = fw(&["plugin", "unload"]);
    let Some(with) = with else {
        eprintln!("netbench: no download with {plugin}");
        return 1;
    };
    println!("METRIC net_tcp_plugin_{name}_mbps={with}");
    println!(
        "METRIC net_plugin_slowdown_{name}_pct={}",
        plain.saturating_sub(with) * 100 / plain.max(1)
    );
    println!("netbench: plugin {name}: {plain} MB/s without, {with} MB/s with: done");
    0
}

fn netbench() -> i64 {
    use core::net::Ipv4Addr;
    let gateway = Ipv4Addr::new(10, 0, 2, 2);
    let mut rtts: alloc::vec::Vec<u64> = (1..=10)
        .filter_map(|seq| libos::sys::ping(gateway.into(), seq).ok())
        .map(|t| t.as_micros() as u64)
        .collect();
    rtts.sort_unstable();
    if let Some(&median) = rtts.get(rtts.len() / 2) {
        println!("METRIC ping_gateway_us={median}");
    }
    let run = tcp_download;
    let mbps = |(bytes, us): (u64, u64)| bytes * 1_000_000 / us.max(1) / (1 << 20);
    // the same download with 50 more rules in front (none matching it); then the
    // rules of /etc/firewall again. Root only (bench runs as root). two
    // downloads each way, alternating, the faster of each: one each made the slowdown 0 or 10 %
    // with the same code, as the host's server varied.
    let text = libos::fs::read_to_string("/etc/firewall").unwrap_or_default();
    let mut many = alloc::string::String::new();
    for i in 0..50 {
        many.push_str(&alloc::format!(
            "deny = in udp port {} from 192.0.2.{i}\n",
            40000 + i
        ));
    }
    many.push_str(&text);
    let (mut plain, mut with) = ((0, 0), None::<u64>);
    for _ in 0..2 {
        match run() {
            Ok(r) => {
                if mbps(r) > mbps(plain) || plain.1 == 0 {
                    plain = r;
                }
            }
            Err(e) => {
                eprintln!("netbench: {e:?}");
                return 1;
            }
        }
        if libos::net::fw_load(&many).is_ok() {
            let r = run();
            let _ = libos::net::fw_load(&text);
            if let Ok(r) = r {
                with = Some(with.unwrap_or(0).max(mbps(r)));
            }
        }
    }
    println!("METRIC net_tcp_mbps={}", mbps(plain));
    if let Some(b) = with {
        let a = mbps(plain);
        println!("METRIC net_tcp_fw_mbps={b}");
        println!(
            "METRIC net_fw_slowdown_pct={}",
            a.saturating_sub(b) * 100 / a.max(1)
        );
    }
    println!("netbench: {} bytes in {} ms: done", plain.0, plain.1 / 1000);
    0
}

/// the network service ends while a connection is open (root: `svc restart net`).
/// The connection must fail with an error, not hang, and the network must come back.
fn netcrash() -> i64 {
    use core::net::{Ipv4Addr, SocketAddrV4};
    use libos::net::TcpStream;
    let gateway = Ipv4Addr::new(10, 0, 2, 2);
    let run = || -> libos::Result<u64> {
        let mut s = TcpStream::connect(SocketAddrV4::new(gateway, 18081).into(), None)?;
        s.write_all(b"GET /bytes/4194304 HTTP/1.1\r\nHost: host\r\n\r\n")?;
        let mut buf = [0u8; 4096];
        s.read(&mut buf)?;
        let mut list = [abi::ServiceInfo::default(); 16];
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
            if libos::sys::ping(gateway.into(), seq).is_ok() {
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

/// it stress, `scale` = 1 for its measurements (100 for a quick warm-up run):
/// 10,000 programs started and ended, a program's share of files open at once, the disk filled
/// and emptied, 1,000 TCP connections one after another to the test host (`xtask` serves port
/// 18081).
/// `xtask stress` compares `free` before and after.
fn stress(scale: u32) -> i64 {
    use core::net::{Ipv4Addr, SocketAddrV4};
    use libos::{Command, fs, net::TcpStream};
    let n = |full: u32| (full / scale).max(1);
    let run = || -> libos::Result<()> {
        let start = libos::now();
        for _ in 0..n(10_000) {
            let pid = Command::new("true").focus(false).spawn()?;
            if libos::wait(pid)? != 0 {
                eprintln!("stress: true failed");
            }
        }
        println!(
            "stress: {} programs in {} ms",
            n(10_000),
            (libos::now() - start).as_millis()
        );

        // Files open at once, up to a program's share of `fs`'s handles (a quarter of 256,
        // ADR-39): the share must hold at least 60, and the one past it must be refused.
        let _ = fs::create_dir("/tmp/stress");
        let mut open = alloc::vec::Vec::new();
        loop {
            match fs::File::create(&alloc::format!("/tmp/stress/f{}", open.len())) {
                Ok(f) => open.push(f),
                Err(libos::Error::NoSpace) => break,
                Err(e) => return Err(e),
            }
            if open.len() > 64 {
                eprintln!("stress: {} files open: past a program's share", open.len());
                return Err(libos::Error::BadRequest);
            }
        }
        let files = open.len();
        if files < 60 {
            eprintln!("stress: only {files} files open at once");
            return Err(libos::Error::NoSpace);
        }
        for (i, f) in open.iter_mut().enumerate() {
            f.write_all(alloc::format!("file {i}\n").as_bytes())?;
        }
        drop(open);
        // The file refused past the share may have been made before its handle was refused.
        let _ = fs::remove_file(&alloc::format!("/tmp/stress/f{files}"));
        for i in 0..files {
            let want = alloc::format!("file {i}\n");
            if fs::read(&alloc::format!("/tmp/stress/f{i}"))? != want.as_bytes() {
                eprintln!("stress: /tmp/stress/f{i} lost its data");
                return Err(libos::Error::BadRequest);
            }
            fs::remove_file(&alloc::format!("/tmp/stress/f{i}"))?;
        }
        fs::remove_dir("/tmp/stress")?;
        println!("stress: {files} files open at once (a program's share)");

        // The disk, filled with 1 MiB writes until it says NoSpace, then emptied.
        let chunk = alloc::vec![0x5au8; 1 << 20];
        let mut written = 0u64;
        let mut f = fs::File::create("/home/stress.fill")?;
        loop {
            match f.write_all(&chunk) {
                Ok(()) => written += chunk.len() as u64,
                Err(libos::Error::NoSpace) => break,
                Err(e) => return Err(e),
            }
            if scale > 1 && written >= 4 << 20 {
                break;
            }
        }
        drop(f);
        fs::remove_file("/home/stress.fill")?;
        fs::sync()?;
        println!("stress: disk filled ({} MiB) and emptied", written >> 20);

        let host: core::net::SocketAddr =
            SocketAddrV4::new(Ipv4Addr::new(10, 0, 2, 2), 18081).into();
        let mut buf = [0u8; 512];
        let start = libos::now();
        for _ in 0..n(1000) {
            let mut s = TcpStream::connect(host, None)?;
            s.write_all(b"GET /bytes/100 HTTP/1.1\r\nHost: host\r\n\r\n")?;
            while s.read(&mut buf)? > 0 {}
        }
        println!(
            "stress: {} TCP connections in {} ms",
            n(1000),
            (libos::now() - start).as_millis()
        );
        Ok(())
    };
    match run() {
        Ok(()) => {
            println!("stress: done");
            0
        }
        Err(e) => {
            eprintln!("stress: {e:?}");
            1
        }
    }
}

/// it fuzz: `seconds` of random requests (any label, any words, random bytes in the
/// shared page) to one server, as the user running it; then the server must still answer and
/// no system service may have restarted. Requests that block by design (reading the terminal,
/// sleeping, connecting) and ones that end this program are left out.
/// "FUZZLAST" in memory, then the request `fuzz` is making (see there).
const FUZZ_MAGIC: u64 = u64::from_le_bytes(*b"FUZZLAST");
static mut FUZZ_LAST: [u64; 8] = [0; 8];

/// `trace`: print a count every 65,536 requests, and each request from number `trace` on
/// (to find the one a run stops at: the requests depend only on the seed).
fn fuzz(server: &str, seconds: u64, seed: u64, trace: Option<u64>) -> i64 {
    use abi::{CAP_DEVICES, CAP_FS, CAP_INIT, CAP_NET, CAP_STDIN, init, net};
    let (slot, shm, shm_len, skip): (usize, usize, usize, &[(u64, u64)]) = match server {
        "init" => (
            CAP_INIT,
            abi::SHM_INIT,
            abi::SHM_INIT_SIZE,
            &[
                (4, init::WAIT),
                (4, init::KILL),
                (4, init::EXIT),
                (4, init::INTERRUPT),
                (4, init::END),
            ],
        ),
        "devices" => (CAP_DEVICES, abi::SHM_INIT, 0, &[(4, abi::devices::SLEEP)]),
        // No pipes: reading one whose write end this program holds waits forever, by design.
        "fs" => (
            CAP_FS,
            abi::SHM_FS,
            abi::SHM_FS_SIZE,
            &[(4, abi::fs::CRASH), (4, abi::fs::PIPE)],
        ),
        "net" => (
            CAP_NET,
            abi::SHM_NET,
            abi::SHM_NET_SIZE,
            &[
                (1, u64::MAX),
                (4, net::TCP_CONNECT),
                (4, net::ACCEPT),
                (4, net::RECV_FROM),
                (4, net::RESOLVE),
                (4, net::PING),
            ],
        ),
        "ui" => (
            CAP_STDIN,
            abi::SHM_UI,
            abi::SHM_UI_SIZE,
            &[
                (1, u64::MAX),
                (4, abi::ui::RAW),
                (4, abi::ui::NEXT_REQUEST),
                (4, abi::ui::MOUSE),
            ],
        ),
        // ADR-49: USB pipes, root only (`USB_CONNECT` first).
        "usb" => {
            if let Err(e) = libos::usb::connect() {
                println!("fuzz usb: connect: {e:?}");
                return 1;
            }
            (abi::CAP_USB, abi::SHM_USB, abi::SHM_USB_SIZE, &[])
        }
        _ => {
            eprintln!("usage: fuzz init|devices|fs|net|ui|usb [seconds] [seed]");
            return 2;
        }
    };
    let restarts = || {
        let mut s = [abi::ServiceInfo::default(); 8];
        let n = libos::sys::services(&mut s).unwrap_or(0);
        s[..n].iter().map(|s| s.restarts).sum::<u32>()
    };
    let before = restarts();
    let mut x = seed.max(1);
    let mut rand = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let edge = [
        0,
        1,
        7,
        4095,
        4096,
        65535,
        65536,
        u32::MAX as u64,
        1 << 63,
        u64::MAX,
    ];
    let (mut sent, mut ok) = (0u64, 0u64);
    let end = libos::now() + core::time::Duration::from_secs(seconds);
    while libos::now() < end {
        let word = |r: u64| match r % 4 {
            0 => edge[(r >> 8) as usize % edge.len()],
            1 => (r >> 8) % 32,
            2 => (r >> 8) % (shm_len as u64 + 64),
            _ => r,
        };
        let label = rand() % 9;
        let mut w = [word(rand()), word(rand()), word(rand())];
        if server == "ui" && label == 2 {
            // Writes to the terminal: short ones, so the console is not flooded with megabytes.
            w[2] %= 256;
        }
        if server == "usb" && label == ipc::Op::Control as u64 && w[0] == abi::usb::TRANSFER {
            // Every transfer with a timeout (1-50 ms): a device that never answers would keep
            // the fuzzer waiting for good.
            w[1] = w[1] & !(0xffff_ffff << 16) | (1 + rand() % 50) << 16;
        }
        // A skipped (label, code): code u64::MAX means every request with that label.
        if skip
            .iter()
            .any(|&(l, c)| l == label && (c == u64::MAX || c == w[0]))
        {
            continue;
        }
        if shm_len > 0 && rand() % 4 == 0 {
            // SAFETY: the page is this program's shared region with the server, mapped at start.
            let page = unsafe { core::slice::from_raw_parts_mut(shm as *mut u8, shm_len) };
            for b in page.iter_mut().take(256) {
                *b = rand() as u8;
            }
        }
        let (mut m0, mut m1, mut m2, mut m3) = (w[0], w[1], w[2], rand());
        let words = rand() % 5;
        if let Some(from) = trace {
            if sent >= from {
                println!(
                    "fuzz: #{sent} label {label} words {words} {:#x} {:#x} {:#x} {m3:#x}",
                    w[0], w[1], w[2]
                );
            } else if sent % 65536 == 0 {
                println!("fuzz: #{sent}");
            }
        }
        // The request in flight, for a host reading the guest's RAM after a hang.
        let now = [FUZZ_MAGIC, sent, label, words, w[0], w[1], w[2], m3];
        // SAFETY: this program's own static, written by this thread only.
        unsafe { core::ptr::write_volatile(&raw mut FUZZ_LAST, now) };
        let info = libos::sel4::seL4_CallWithMRsWithoutIPCBuffer(
            slot as u64,
            libos::sel4::seL4_MessageInfo::new(label, 0, 0, words),
            Some(&mut m0),
            Some(&mut m1),
            Some(&mut m2),
            Some(&mut m3),
        );
        sent += 1;
        if info.get_label() == 0 {
            ok += 1;
        }
    }
    // Still answering, and nothing restarted.
    let alive = match server {
        "init" => libos::sys::meminfo().is_ok(),
        "devices" => libos::Handle::from_slot(CAP_DEVICES)
            .control(abi::devices::WALL_CLOCK, 0)
            .is_ok(),
        "fs" => libos::fs::metadata("/").is_ok(),
        "net" => libos::sys::net_info().is_ok(),
        "usb" => libos::usb::list().is_ok(),
        _ => libos::Handle::from_slot(CAP_STDIN)
            .control(abi::ui::PENDING, 0)
            .is_ok(),
    };
    let restarted = restarts() - before;
    println!("fuzz {server}: {sent} requests ({ok} accepted) in {seconds} s, seed {seed}");
    if alive && restarted == 0 {
        println!("FUZZ {server}: PASS");
        0
    } else {
        println!("FUZZ {server}: FAIL (answers: {alive}, service restarts: {restarted})");
        1
    }
}

/// it soak: random work for `seconds` (programs through pipes, files written and read
/// back, HTTP downloads from the test host, pings, a crashing and a memory-eating program),
/// with a line a minute. Passes when every check held and no system service restarted.
/// earlier, `chaos`: every `CHAOS_EVERY` a random service, driver or running
/// WebAssembly module is killed (test builds let root end a service, as a crash). Every
/// service must be running again within `CHAOS_BACK`. An operation that fails within that
/// long after a crash is not counted (the service it uses was starting again); data read
/// back wrong always is.
const CHAOS_EVERY: u64 = 300;
const CHAOS_BACK: u64 = 10;

/// `chaos`: a random service, driver or module every `CHAOS_EVERY`; `chaos=<name>:<s>` (earlier
/// , to reproduce a hang in minutes): that service only, every `s` seconds.
struct Chaos {
    only: Option<alloc::string::String>,
    every: u64,
}

impl Chaos {
    fn parse(arg: &str) -> Option<Chaos> {
        if arg == "chaos" {
            return Some(Chaos {
                only: None,
                every: CHAOS_EVERY,
            });
        }
        let (name, every) = arg.strip_prefix("chaos=")?.split_once(':')?;
        Some(Chaos {
            // `*`: any, as `chaos`, only more often.
            only: (name != "*").then(|| name.into()),
            every: every.parse().ok().filter(|&s| s > 0)?,
        })
    }
}

fn soak(seconds: u64, seed: u64, chaos: Option<Chaos>) -> i64 {
    use core::net::{Ipv4Addr, SocketAddrV4};
    use libos::{Command, Stdio, fs, net::TcpStream};
    let host = Ipv4Addr::new(10, 0, 2, 2);
    let restarts = || {
        let mut s = [abi::ServiceInfo::default(); 8];
        let n = libos::sys::services(&mut s).unwrap_or(0);
        s[..n].iter().map(|s| s.restarts).sum::<u32>()
    };
    // A program's output through a pipe, and its exit code.
    let run = |prog: &str, args: &[&str]| -> libos::Result<(i64, usize)> {
        let (mut r, w) = fs::pipe()?;
        let pid = Command::new(prog)
            .args(args)
            .stdout(Stdio::Handle(w.handle()))
            .stderr(Stdio::Handle(w.handle()))
            .focus(false)
            .spawn()?;
        drop(w);
        let (mut buf, mut total) = ([0u8; 1024], 0);
        loop {
            stuck_check(prog, pid, &r);
            match r.read(&mut buf)? {
                0 => break,
                n => total += n,
            }
        }
        Ok((libos::wait(pid)?, total))
    };
    let before = restarts();
    let mut x = seed.max(1);
    let mut rand = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let _ = fs::create_dir("/tmp/soak");
    let (start, mut minute, mut ops) = (libos::now(), 0, 0u64);
    let errors = core::cell::Cell::new(0u64);
    // Chaos: when the last crash was; failures soon after it are the restart's.
    let crashed = core::cell::Cell::new(None::<core::time::Duration>);
    let excused = core::cell::Cell::new(0u64);
    let fail = |what: &str, e: &dyn core::fmt::Debug| {
        if crashed
            .get()
            .is_some_and(|t| (libos::now() - t).as_secs() < CHAOS_BACK)
        {
            excused.set(excused.get() + 1);
            return;
        }
        eprintln!("soak: {what}: {e:?}");
        errors.set(errors.get() + 1);
    };
    let data_error = |what: &str| {
        eprintln!("soak: {what}");
        errors.set(errors.get() + 1);
    };
    let every = chaos.as_ref().map_or(CHAOS_EVERY, |c| c.every);
    let only = chaos.as_ref().and_then(|c| c.only.clone());
    let chaos = chaos.is_some();
    let mut next_crash = start + core::time::Duration::from_secs(every);
    let mut crashes = 0u64;
    let mut late_seen = 0u64;
    let free_start = libos::sys::meminfo().map_or(0, |m| m.free >> 10);
    let crash = "/usr/share/wasm/crash.wasm";
    while (libos::now() - start).as_secs() < seconds {
        let r = rand();
        match r % 12 {
            0 => match run("ls", &["-l", "/bin"]) {
                Ok((0, n)) if n > 0 => {}
                other => fail("ls", &other),
            },
            1 => match run("ps", &[]) {
                Ok((0, _)) => {}
                other => fail("ps", &other),
            },
            2 => {
                let len = 1 + (r >> 8) as usize % (256 << 10);
                let path = alloc::format!("/tmp/soak/f{}", (r >> 32) % 8);
                let data: alloc::vec::Vec<u8> = (0..len).map(|i| (i as u64 ^ r) as u8).collect();
                match fs::write(&path, &data).and_then(|()| fs::read(&path)) {
                    Ok(back) if back == data => {}
                    Ok(_) => data_error("file read back differs"),
                    Err(e) => fail("file", &e),
                }
                let _ = fs::remove_file(&path);
            }
            3 => {
                let want = 1 + (r >> 8) % (64 << 10);
                let got = TcpStream::connect(SocketAddrV4::new(host, 18081).into(), None).and_then(
                    |mut s| {
                        // A stalled transfer is an error, not a soak stuck for the night.
                        s.set_read_timeout(Some(core::time::Duration::from_secs(30)))?;
                        s.write_all(
                            alloc::format!("GET /bytes/{want} HTTP/1.1\r\nHost: h\r\n\r\n")
                                .as_bytes(),
                        )?;
                        let (mut buf, mut total) = ([0u8; 2048], 0u64);
                        loop {
                            match s.read(&mut buf)? {
                                0 => break Ok(total),
                                n => total += n as u64,
                            }
                        }
                    },
                );
                match got {
                    Ok(n) if n >= want => {}
                    other => fail("http", &other),
                }
            }
            4 => {
                if let Err(e) = libos::sys::ping(host.into(), (r >> 8) as u16) {
                    fail("ping", &e);
                }
            }
            5 => match run("crash", &[]) {
                Ok((code, _)) if code == abi::init::KILLED => {}
                other => fail("crash", &other),
            },
            6 => match run("hog", &[]) {
                Ok(_) => {}
                Err(e) => fail("hog", &e),
            },
            // WebAssembly modules that fail on purpose, and one that works.
            7 => match run("run", &[crash, "oob"]) {
                Ok((134, _)) => {}
                other => fail("crash.wasm oob", &other),
            },
            8 => match run("run", &["--fuel", "200", crash, "loop"]) {
                Ok((152, _)) => {}
                other => fail("crash.wasm loop", &other),
            },
            9 => match run("run", &[crash, "alloc"]) {
                Ok((134, _)) => {}
                other => fail("crash.wasm alloc", &other),
            },
            10 => match run("run", &["/usr/share/wasm/hello.wasm"]) {
                Ok((3, _)) => {}
                other => fail("hello.wasm", &other),
            },
            _ => match run("true", &[]) {
                Ok((0, _)) => {}
                other => fail("true", &other),
            },
        }
        ops += 1;
        // A timer over a second late, when it happens (the lateness survives the stall).
        let late = libos::Handle::from_slot(abi::CAP_DEVICES)
            .control(abi::devices::TIMER_LATE, 0)
            .unwrap_or(0);
        if late != late_seen && ((late >> 32) > 1000 || (late & 0xffff_ffff) > 1000) {
            late_seen = late;
            eprintln!("soak: {}", timer_late());
        }
        if chaos && libos::now() >= next_crash {
            next_crash += core::time::Duration::from_secs(every);
            crashes += 1;
            if let Err(what) = chaos_crash(rand(), only.as_deref()) {
                data_error(&what);
            }
            // /tmp is fs's RAM: gone when fs was the one killed.
            let _ = fs::create_dir("/tmp/soak");
            crashed.set(Some(libos::now()));
        }
        let m = (libos::now() - start).as_secs() / 60;
        if m > minute {
            minute = m;
            let free = libos::sys::meminfo().map_or(0, |m| m.free >> 10);
            println!(
                "soak: {minute} min, {ops} ops, {} errors, free {free} KiB, service restarts {}",
                errors.get(),
                restarts() - before
            );
        }
    }
    let _ = fs::remove_dir("/tmp/soak");
    // every process's memory came back (services' caches may have grown a little).
    let end = libos::sys::meminfo().ok();
    let free_end = end.map_or(0, |m| m.free >> 10);
    println!("soak: free {free_start} KiB at the start, {free_end} KiB at the end");
    // heap pieces that fell back to 4 KiB pages, since boot.
    println!(
        "soak: {} heap pieces in 4 KiB pages for want of a free 2 MiB block",
        end.map_or(0, |m| m.small_fallbacks)
    );
    if free_start.saturating_sub(free_end) > 8 << 10 {
        fail("memory not given back (KiB)", &(free_start - free_end));
    }
    let (restarted, errors) = (restarts() - before, errors.get());
    println!(
        "soak: {ops} operations in {seconds} s, {errors} errors, {restarted} service restarts"
    );
    if chaos {
        println!(
            "soak: chaos: {crashes} crashes, {} failures excused (within {CHAOS_BACK} s of one)",
            excused.get()
        );
    }
    println!("soak: {}", timer_late());
    // how long fs took to act on init's "client ended" (a stashed signal made it 60 s).
    if let Ok(v) = libos::Handle::from_slot(abi::CAP_FS).control(abi::fs::NOTIFY_DELAY, 0) {
        println!(
            "soak: fs acted on init's \"client ended\" at most {} ms after it",
            v & 0xffff_ffff
        );
    }
    // Chaos restarts services on purpose; without it, any restart is a failure.
    if errors == 0 && (chaos || restarted == 0) {
        println!("SOAK: PASS");
        0
    } else {
        println!("SOAK: FAIL");
        1
    }
}

/// chaos runs hung for good on a child's pipe (soak min 12 to 276), freed only by
/// activity from outside. Waits for the pipe at most 60 s at a time: a pipe found ready only by
/// asking again is a lost wakeup; a pipe still empty is nudged server by server, to name the
/// one whose wakeup went missing.
/// `bench timers <secs>` (`cargo xtask timers`): sleeps of 1-300 ms with nothing
/// else running, for `secs`. A missed timer interrupt shows as a sleep over a second late and a
/// rescue by `devices`' PL031 backup (without it, a hang until another interrupt).
fn timers(secs: u64) -> i64 {
    use core::time::Duration;
    let start = libos::now();
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    let (mut n, mut max, mut over, mut minute) = (0u64, Duration::ZERO, 0u64, 0);
    while (libos::now() - start).as_secs() < secs {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let want = Duration::from_millis(1 + x % 300);
        let t0 = libos::now();
        if let Err(e) = libos::sleep(want) {
            eprintln!("timers: sleep: {e:?}");
            return 1;
        }
        let late = (libos::now() - t0).saturating_sub(want);
        n += 1;
        max = max.max(late);
        if late >= Duration::from_secs(1) {
            over += 1;
            eprintln!(
                "timers: a {} ms sleep woke {} ms late; {}",
                want.as_millis(),
                late.as_millis(),
                timer_late()
            );
        }
        let m = (libos::now() - start).as_secs() / 60;
        if m > minute {
            minute = m;
            println!(
                "timers: {minute} min, {n} sleeps, max late {} ms; {}",
                max.as_millis(),
                timer_late()
            );
        }
    }
    println!(
        "timers: {n} sleeps in {secs} s, max late {} ms, {over} over a second; {}",
        max.as_millis(),
        timer_late()
    );
    // The backup wakes a missed timer within about 4 s; later means nothing woke it.
    if max < Duration::from_secs(5) {
        println!("TIMERS: PASS");
        0
    } else {
        println!("TIMERS: FAIL");
        1
    }
}

/// How late `devices`' timer has been at most (`devices::TIMER_LATE`): its thread late means
/// the kernel woke it late; only its sleepers late, `devices` itself. And how often the PL031
/// backup woke it (`TIMER_RESCUES`). Both count since `devices` last started.
fn timer_late() -> alloc::string::String {
    let devices = libos::Handle::from_slot(abi::CAP_DEVICES);
    let r = devices.control(abi::devices::TIMER_RESCUES, 0).unwrap_or(0);
    match devices.control(abi::devices::TIMER_LATE, 0) {
        Ok(v) => alloc::format!(
            "timer late at most: thread {} ms, sleepers {} ms; rescued by the RTC {} times; yielded again {} times",
            v >> 32,
            v & 0xffff_ffff,
            r & 0xffff_ffff,
            r >> 32
        ),
        Err(e) => alloc::format!("timer late: {e:?}"),
    }
}

fn stuck_check(prog: &str, pid: u64, r: &libos::fs::File) {
    use core::time::Duration;
    use libos::{PollFd, poll};
    let ready = |secs| {
        let mut fds = [PollFd::new(r.source(), libos::poll::READ)];
        let t0 = libos::now();
        let n = poll(&mut fds, Some(Duration::from_secs(secs))).unwrap_or(1);
        (n, (libos::now() - t0).as_secs())
    };
    match ready(60) {
        (0, _) => {}
        (_, s) if s >= 59 => {
            eprintln!(
                "soak: stuck: {prog} (pid {pid}): a 60 s poll of its pipe returned after {s} s; {}",
                timer_late()
            );
            return;
        }
        _ => return,
    }
    eprintln!(
        "soak: stuck: {prog} (pid {pid}): nothing on its pipe for 60 s; {}",
        timer_late()
    );
    // What init and fs know, before anything is nudged (init first: asking fs lets it act on
    // what it held back).
    let mut list = [abi::ProcInfo::default(); 64];
    let n = libos::sys::ps(&mut list).unwrap_or(0);
    match list[..n].iter().find(|p| p.pid == pid) {
        Some(p) => eprintln!(
            "soak: stuck: pid {pid}: state {}, client {}",
            p.state, p.index
        ),
        None => eprintln!("soak: stuck: pid {pid}: not running (ended)"),
    }
    let fs = libos::Handle::from_slot(abi::CAP_FS);
    match fs.call(ipc::Op::Control, abi::fs::PIPE_STATE, 0, r.handle()) {
        Ok(v) => eprintln!(
            "soak: stuck: its pipe: {} bytes, {} readers, {} writers, {} armed ({} ours), {} handles, a writer is client {}",
            v & 0xffff,
            v >> 16 & 0xff,
            v >> 24 & 0xff,
            v >> 32 & 0xff,
            v >> 40 & 0xff,
            v >> 48 & 0xff,
            v >> 56
        ),
        Err(e) => eprintln!("soak: stuck: its pipe: {e:?}"),
    }
    match fs.control(abi::fs::NOTIFY_DELAY, 0) {
        Ok(v) => eprintln!(
            "soak: stuck: fs acted on init's last \"client ended\" {} ms after it (at most {} ms)",
            v >> 32,
            v & 0xffff_ffff
        ),
        Err(e) => eprintln!("soak: stuck: fs notify delay: {e:?}"),
    }
    let nudges: [(&str, &dyn Fn()); 3] = [
        ("fs", &|| {
            let _ = libos::fs::statfs();
        }),
        ("devices", &|| {
            let _ = libos::random(&mut [0u8; 8]);
        }),
        ("net", &|| {
            let _ = libos::sys::ping(core::net::Ipv4Addr::new(10, 0, 2, 2).into(), 1);
        }),
    ];
    for (name, nudge) in nudges {
        nudge();
        if ready(5).0 != 0 {
            eprintln!(
                "soak: stuck: {prog} (pid {pid}): its pipe moved after nudging {name}; {}",
                timer_late()
            );
            return;
        }
    }
    eprintln!("soak: stuck: {prog} (pid {pid}): no nudge moved it; waiting on");
}

/// One chaos crash, chosen by `r`: a running service or driver (never `login`, which holds this
/// session), or a WebAssembly module started for it. Then every service that ran must run
/// again within `CHAOS_BACK`.
fn chaos_crash(r: u64, only: Option<&str>) -> Result<(), alloc::string::String> {
    use alloc::format;
    let mut list = [abi::ServiceInfo::default(); 16];
    let n = libos::sys::services(&mut list).unwrap_or(0);
    let name = |s: &abi::ServiceInfo| {
        let len = s.name.iter().position(|&b| b == 0).unwrap_or(16);
        alloc::string::String::from(core::str::from_utf8(&s.name[..len]).unwrap_or("?"))
    };
    let targets: alloc::vec::Vec<(alloc::string::String, u64)> = list[..n]
        .iter()
        .filter(|s| s.state == 0 && s.pid != 0 && name(s) != "login")
        .map(|s| (name(s), s.pid))
        .collect();
    let running: alloc::vec::Vec<alloc::string::String> =
        targets.iter().map(|t| t.0.clone()).collect();
    let t0 = libos::now();
    let pick = match only {
        Some(o) => targets
            .iter()
            .position(|t| t.0 == o)
            .ok_or_else(|| format!("chaos: no running {o}"))?,
        None => r as usize % (targets.len() + 1),
    };
    match pick {
        k if k < targets.len() => {
            let (who, pid) = &targets[k];
            libos::sys::kill(*pid).map_err(|e| format!("chaos: cannot kill {who}: {e:?}"))?;
            libos::println!("chaos: killed {who} (pid {pid})");
        }
        _ => {
            // A module in the middle of its work.
            let pid = libos::Command::new("run")
                .args(&[
                    "--fuel",
                    "100000000000",
                    "/usr/share/wasm/crash.wasm",
                    "loop",
                ])
                .focus(false)
                .spawn()
                .map_err(|e| format!("chaos: cannot start a module: {e:?}"))?;
            let _ = libos::sleep(core::time::Duration::from_millis(500));
            let _ = libos::sys::kill(pid);
            let code = libos::wait(pid).map_err(|e| format!("chaos: module: {e:?}"))?;
            libos::println!("chaos: killed a WebAssembly module (pid {pid}, code {code})");
        }
    }
    // Back: every service that ran runs again.
    loop {
        let n = libos::sys::services(&mut list).unwrap_or(0);
        let back = running.iter().all(|who| {
            list[..n]
                .iter()
                .any(|s| name(s) == *who && s.state == 0 && s.pid != 0)
        });
        let waited = (libos::now() - t0).as_millis();
        if back {
            libos::println!("chaos: every service running again after {waited} ms");
            return Ok(());
        }
        if waited as u64 > CHAOS_BACK * 1000 {
            return Err(format!("chaos: services not back after {CHAOS_BACK} s"));
        }
        let _ = libos::sleep(core::time::Duration::from_millis(100));
    }
}

/// the socket API over loopback, `poll` on sockets and a pipe, its
/// timeout, non-blocking calls, `shutdown`, local and peer addresses, options, UDP, and `ss`.
/// Prints `METRIC poll_wake_us` and `METRIC loopback_mbps`, then `nettest: PASS` or what failed.
fn nettest() -> i64 {
    use core::net::{IpAddr, Ipv4Addr, SocketAddr};
    use core::time::Duration;
    use libos::net::{Shutdown, TcpListener, TcpStream, UdpSocket};
    use libos::poll::{READ, WRITE};
    use libos::{Error, PollFd, poll};

    let local = |port| SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let check = |what: &str, ok: bool| {
        if !ok {
            println!("nettest: FAIL: {what}");
        }
        ok
    };
    let run = || -> libos::Result<bool> {
        let mut good = true;
        let l = TcpListener::bind(5555)?;
        let mut c = TcpStream::connect(local(5555), None)?;
        let (mut s, peer) = l.accept()?;
        good &= check("peer address", c.peer_addr()? == local(5555));
        good &= check("accept's peer", peer == c.local_addr()?);
        good &= check("local address", s.local_addr()?.port() == 5555);
        c.set_nodelay(true)?;
        c.set_keepalive(Some(Duration::from_secs(1)))?;

        // Non-blocking: nothing there yet.
        s.set_nonblocking(true)?;
        let mut buf = alloc::vec![0u8; 8192];
        good &= check("WouldBlock", s.read(&mut buf) == Err(Error::WouldBlock));

        // poll's timeout, then a byte that wakes it.
        let mut fds = [PollFd::new(s.source(), READ)];
        let t = libos::now();
        good &= check(
            "timeout",
            poll(&mut fds, Some(Duration::from_millis(50)))? == 0,
        );
        good &= check(
            "timeout length",
            libos::now() - t >= Duration::from_millis(50),
        );
        // ten wakes, the median: one varied with how the host ran the VM.
        let mut wakes = alloc::vec::Vec::new();
        for _ in 0..10 {
            let t = libos::now();
            c.write_all(b"x")?;
            let n = poll(&mut fds, Some(Duration::from_secs(2)))?;
            wakes.push((libos::now() - t).as_micros());
            good &= check("poll wakes", n == 1 && fds[0].ready & READ != 0);
            good &= check("read after poll", s.read(&mut buf)? == 1);
        }
        wakes.sort_unstable();
        println!("METRIC poll_wake_us={}", wakes[wakes.len() / 2]);

        // A pipe and a socket in one poll: only the pipe is ready.
        let (mut r, mut w) = libos::fs::pipe()?;
        w.write_all(b"pipe")?;
        let mut two = [PollFd::new(s.source(), READ), PollFd::new(r.source(), READ)];
        let n = poll(&mut two, Some(Duration::from_secs(1)))?;
        good &= check(
            "pipe ready",
            n == 1 && two[1].ready & READ != 0 && two[0].ready == 0,
        );
        good &= check("pipe read", r.read(&mut buf)? == 4);

        // shutdown(Write): the other side reads the end of data.
        c.shutdown(Shutdown::Write)?;
        let n = poll(&mut fds, Some(Duration::from_secs(2)))?;
        good &= check("end of data", n == 1 && s.read(&mut buf)? == 0);
        drop((c, s));

        // UDP over loopback.
        let (u1, u2) = (UdpSocket::bind(0)?, UdpSocket::bind(0)?);
        let to = local(u2.local_addr()?.port());
        u1.send_to(b"datagram", to)?;
        let mut fu = [PollFd::new(u2.source(), READ)];
        good &= check(
            "udp ready",
            poll(&mut fu, Some(Duration::from_secs(1)))? == 1,
        );
        let (k, from) = u2.recv_from(&mut buf)?;
        good &= check("udp data", k == 8 && from.port() == u1.local_addr()?.port());
        // 8000 bytes in one datagram, fragmented over loopback (MTU 1500).
        u1.send_to(&[0x42; 8000], to)?;
        good &= check(
            "udp fragmented",
            poll(&mut fu, Some(Duration::from_secs(1)))? == 1,
        );
        let (k, _) = u2.recv_from(&mut buf)?;
        good &= check(
            "udp reassembled",
            k == 8000 && buf[..k].iter().all(|&b| b == 0x42),
        );
        // ...and IPv6 loopback.
        let six = TcpListener::bind(5556)?;
        let mut c6 = TcpStream::connect("[::1]:5556".parse().unwrap(), None)?;
        let (mut s6, _) = six.accept()?;
        c6.write_all(b"v6")?;
        good &= check("::1", s6.read(&mut buf)? == 2 && c6.peer_addr()?.is_ipv6());

        // `ss` sees the listening socket.
        let pid = libos::Command::new("ss").arg("-l").spawn()?;
        libos::wait(pid)?;

        // Throughput: 20 MiB through loopback, one program writing and reading by poll.
        let mut c = TcpStream::connect(local(5555), None)?;
        let (mut s, _) = l.accept()?;
        c.set_nonblocking(true)?;
        s.set_nonblocking(true)?;
        let total = 20usize << 20;
        let (mut sent, mut got) = (0usize, 0usize);
        let chunk = alloc::vec![0x5au8; 8192];
        let start = libos::now();
        while got < total {
            let mut fds = [
                PollFd::new(c.source(), if sent < total { WRITE } else { 0 }),
                PollFd::new(s.source(), READ),
            ];
            poll(&mut fds, Some(Duration::from_secs(5)))?;
            if sent < total {
                match c.write(&chunk[..(total - sent).min(chunk.len())]) {
                    Ok(n) => sent += n,
                    Err(Error::WouldBlock) => {}
                    Err(e) => return Err(e),
                }
            }
            match s.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(Error::WouldBlock) => {}
                Err(e) => return Err(e),
            }
        }
        let us = (libos::now() - start).as_micros().max(1) as usize;
        println!("METRIC loopback_mbps={}", got / us);
        good &= check("throughput bytes", got == total);
        Ok(good)
    };
    match run() {
        Ok(true) => {
            println!("nettest: PASS");
            0
        }
        Ok(false) => 1,
        Err(e) => {
            println!("nettest: FAIL: {e:?}");
            1
        }
    }
}

/// a pseudo-terminal end to end. A shell on a new pty prints a line; its master
/// reads it (through `poll`); a line typed into the master reaches a second shell's `cat`.
fn ptytest() -> i64 {
    use libos::pty::Pty;
    use libos::{Command, PollFd, Stdio, poll};
    let pty = match Pty::open(libos::ids().uid) {
        Ok(p) => p,
        Err(e) => {
            println!("ptytest: open: {e:?}");
            return 1;
        }
    };
    let child = Command::new("/bin/shell")
        .arg("-c")
        .arg("echo pty-hello")
        .tty(pty.tty())
        .stdin(Stdio::Console)
        .stdout(Stdio::Console)
        .stderr(Stdio::Console)
        .spawn();
    let pid = match child {
        Ok(p) => p,
        Err(e) => {
            println!("ptytest: spawn: {e:?}");
            return 1;
        }
    };
    let code = libos::wait(pid);
    let mut got = alloc::vec::Vec::new();
    let mut buf = [0u8; 256];
    for _ in 0..20 {
        let mut fds = [PollFd::new(pty.source(), poll::READ)];
        let _ = libos::poll(&mut fds, Some(core::time::Duration::from_millis(100)));
        match pty.read(&mut buf) {
            Ok(n) => got.extend_from_slice(&buf[..n]),
            Err(libos::Error::WouldBlock) => {}
            Err(e) => {
                println!("ptytest: read: {e:?}");
                break;
            }
        }
        if got.windows(9).any(|w| w == b"pty-hello") {
            break;
        }
    }
    let text = alloc::string::String::from_utf8_lossy(&got);
    println!(
        "ptytest: shell on tty {} ended {code:?}; master read {:?}",
        pty.tty(),
        text
    );
    if text.contains("pty-hello") {
        println!("ptytest: PASS");
        0
    } else {
        println!("ptytest: FAIL");
        1
    }
}

/// `grab mem|socks|tcp|files|shares` (ADR-39): takes as much as it is given (RAM in
/// MiB, UDP sockets, TCP buffers through listeners, open files, shared tokens), says how much,
/// then holds it until killed. Others must still get theirs.
fn grab(what: &str) -> i64 {
    use libos::net::{TcpListener, UdpSocket};
    let mut held: alloc::vec::Vec<alloc::boxed::Box<dyn core::any::Any>> = alloc::vec::Vec::new();
    let mut tokens = 0;
    let file = libos::fs::File::open("/etc/services");
    for i in 0..16384u16 {
        let got: Option<alloc::boxed::Box<dyn core::any::Any>> = match what {
            "mem" => {
                let mut v: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
                v.try_reserve_exact(1 << 20).ok().map(|()| {
                    v.resize(1 << 20, 0x5a);
                    alloc::boxed::Box::new(v) as _
                })
            }
            "socks" => UdpSocket::bind(40000 + i)
                .ok()
                .map(|s| alloc::boxed::Box::new(s) as _),
            "tcp" => TcpListener::bind(42000 + i)
                .ok()
                .map(|l| alloc::boxed::Box::new(l) as _),
            "files" => libos::fs::File::open("/etc/services")
                .ok()
                .map(|f| alloc::boxed::Box::new(f) as _),
            "shares" => match &file {
                Ok(f) if libos::fs::share(f.handle()).is_ok() => {
                    tokens += 1;
                    Some(alloc::boxed::Box::new(()) as _)
                }
                _ => None,
            },
            _ => {
                eprintln!("usage: grab mem|socks|tcp|files|shares");
                return 2;
            }
        };
        match got {
            Some(g) => held.push(g),
            None => break,
        }
    }
    println!("grab: holding {} {what}", held.len().max(tokens));
    let _ = libos::wait(libos::getpid());
    drop(held);
    1
}

/// `shrink` (ADR-39): holds 32 MiB, lets it go, and checks that the system has it
/// back, but for the slack a heap keeps (8 MiB). Then again, timed: growing and giving back.
/// what dynamic memory costs. `alloc_32mib_ms`: 32 MiB from `init` at once
/// (the plan's 256 MiB is more than a program's quarter of a 256 MiB or 1 GB machine,
/// ADR-39). `grow_2mib_us`: with that held, a block that needs one more 2 MiB piece; the median
/// of 8 (the first may fit in what the 32 MiB left over).
fn membench() -> i64 {
    let start = libos::now();
    let mut big: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    if big.try_reserve_exact(32 << 20).is_err() {
        println!("membench: FAIL: no 32 MiB");
        return 1;
    }
    println!(
        "METRIC alloc_32mib_ms={}",
        (libos::now() - start).as_millis()
    );
    let mut times = alloc::vec::Vec::new();
    let mut held = alloc::vec::Vec::new();
    for _ in 0..8 {
        let t = libos::now();
        let mut v: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
        if v.try_reserve_exact((2 << 20) - (64 << 10)).is_err() {
            println!("membench: FAIL: no 2 MiB more");
            return 1;
        }
        times.push((libos::now() - t).as_micros() as u64);
        held.push(v);
    }
    times.sort_unstable();
    println!("METRIC grow_2mib_us={}", times[times.len() / 2]);
    drop((held, big));
    println!("membench: done");
    0
}

/// 1 to 32 programs asking `fs` at once (a `stat` of `/`, its cheapest request
/// through a path; one CPU: they take turns). For each count: requests a second over all of
/// them (from the first spawn to the last exit, spawning included), the share slower than
/// 100 µs, and the slowest.
fn ipcload() -> i64 {
    use libos::Command;
    const CALLS: u64 = 64_000;
    for n in [1u64, 4, 16, 32] {
        let rounds = alloc::format!("{}", CALLS / n);
        let start = libos::now();
        let mut pids = alloc::vec::Vec::new();
        for _ in 0..n {
            match Command::new("ipcload")
                .args(&["worker", rounds.as_str()])
                .focus(false)
                .spawn()
            {
                Ok(pid) => pids.push(pid),
                Err(e) => {
                    println!("ipcload: FAIL: spawn {e:?}");
                    return 1;
                }
            }
        }
        let (mut slow, mut slowest) = (0, 0);
        for pid in pids {
            // Each exit code: requests slower than 100 µs << 32 | the slowest in µs.
            match libos::wait(pid) {
                Ok(c) if c >= 0 => {
                    slow += c >> 32;
                    slowest = slowest.max(c & 0xffff_ffff);
                }
                other => {
                    println!("ipcload: FAIL: a worker of {n} ended {other:?}");
                    return 1;
                }
            }
        }
        let took = (libos::now() - start).as_micros().max(1) as u64;
        println!("METRIC fs_{n}_calls_per_s={}", CALLS * 1_000_000 / took);
        println!(
            "METRIC fs_{n}_over_100us_permille={}",
            slow as u64 * 1000 / CALLS
        );
        println!("METRIC fs_{n}_slowest_us={slowest}");
    }
    println!("ipcload: done");
    0
}

/// One `ipcload` client: `rounds` stats of `/`, each timed. Exit code: those slower than
/// 100 µs << 32 | the slowest in µs; -1 if one failed.
fn ipcload_worker(rounds: u64) -> i64 {
    let (mut slow, mut slowest) = (0i64, 0i64);
    for _ in 0..rounds {
        let t = libos::now();
        if libos::fs::metadata("/").is_err() {
            return -1;
        }
        let us = (libos::now() - t).as_micros() as i64;
        slow += (us > 100) as i64;
        slowest = slowest.max(us);
    }
    slow << 32 | slowest.min(u32::MAX as i64)
}

fn shrink() -> i64 {
    let free = || libos::sys::meminfo().map_or(0, |m| m.free >> 20);
    let before = free();
    let start = libos::now();
    let mut held = 0;
    for _ in 0..4 {
        let mut v: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
        if v.try_reserve_exact(32 << 20).is_err() {
            println!("shrink: could not get 32 MiB ({before} MiB free)");
            return 1;
        }
        v.resize(32 << 20, 1);
        held = held.max(before.saturating_sub(free()));
    }
    let after = free();
    let ms = (libos::now() - start).as_millis();
    println!(
        "shrink: {before} MiB free, {held} MiB less while holding 32 MiB, {after} MiB after; 4 rounds in {ms} ms"
    );
    if before.saturating_sub(after) <= 10 {
        println!("shrink: given back");
        0
    } else {
        println!("shrink: {} MiB kept", before - after);
        1
    }
}
