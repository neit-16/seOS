//! Sample and test programs, one multi-call binary (ADR-11): the program name (first argument)
//! picks the command. Written against `libos` only.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use core::ptr;
use core::time::Duration;

use libos::{abi, eprintln, println};
use server::{Ctx, Handler, Op, Reply, Request, Response, Status};

libos::entry!(main);

fn main(args: libos::Args) -> i64 {
    match args.get(0).unwrap_or("") {
        "hello" => {
            println!("Hello from a process");
            0
        }
        "exit" => args.get(1).and_then(|c| c.parse().ok()).unwrap_or(0),
        "counter" => counter(args.get(1).and_then(|n| n.parse().ok()).unwrap_or(10)),
        "spin" => loop {
            core::hint::spin_loop();
        },
        "crash" => {
            // SAFETY: none; the point is the fault. Address 0 is never mapped.
            unsafe { ptr::read_volatile(ptr::null::<u32>()) as i64 }
        }
        "wx" => jump_to_data(),
        "hog" => hog(),
        "keep" => keep(),
        "peek" => {
            // SAFETY: none; HEAP_BASE is unmapped here (another process's heap is not visible).
            unsafe { ptr::read_volatile(abi::HEAP_BASE as *const u64) as i64 }
        }
        "pause" => {
            // Waiting for ourselves never ends: blocks until killed.
            let _ = libos::wait(libos::getpid());
            1
        }
        // Started by init when the power button is pressed: flush the disk, then power off.
        "poweroff" => {
            libos::shutdown();
            1
        }
        "fsbench" => fsbench(),
        "fscrash" => {
            // Test builds only: fs panics on purpose; init starts it again.
            let fs = libos::Handle::from_slot(abi::CAP_FS);
            println!("fscrash: {:?}", fs.control(abi::fs::CRASH, 0));
            0
        }
        "ipc-server" => server::run(&mut Echo),
        "ipc-client" => ipc_client(),
        "greet" => greet(),
        "typing" => typing(),
        "parent" => parent(),
        name => {
            eprintln!("demo: unknown program {name}");
            127
        }
    }
}

/// Prints `1..=n`, one number every 100 ms (`sleep`: one-shot timer in `devices`).
fn counter(n: u64) -> i64 {
    for i in 1..=n {
        if libos::sleep(Duration::from_millis(100)).is_err() {
            return 1;
        }
        println!("counter: {i}");
    }
    0
}

/// Jumps into a writable data page holding a valid instruction: the CPU must refuse to fetch it.
fn jump_to_data() -> i64 {
    static mut CODE: u32 = 0;
    // Written at run time so the instruction lives in a writable (.bss) page.
    // SAFETY: single-threaded; nothing else uses CODE.
    unsafe { ptr::addr_of_mut!(CODE).write_volatile(0xd65f_03c0) }; // `ret`
    // SAFETY: none; data pages are mapped ExecuteNever, so this faults instead of returning.
    let f: extern "C" fn() = unsafe { core::mem::transmute(ptr::addr_of_mut!(CODE)) };
    f();
    println!("wx: executed a data page");
    1
}

/// Grows a vector 64 KiB at a time until the program's memory pool is exhausted.
fn hog() -> i64 {
    const STEP: usize = 64 << 10;
    let mut v: Vec<u8> = Vec::new();
    while v.try_reserve_exact(STEP).is_ok() {
        v.resize(v.len() + STEP, 0xa5);
    }
    println!("hog: out of memory after {} KiB", v.len() / 1024);
    0
}

/// Puts a value on its heap (at HEAP_BASE), then waits to be killed.
fn keep() -> i64 {
    let v: Vec<u64> = alloc::vec![0x5ec2e7; 512];
    let _ = libos::wait(libos::getpid());
    v[0] as i64
}

/// The sample server: echoes through the session region; also the other end of the
/// IPC benchmark.
struct Echo;

impl Handler for Echo {
    fn request(&mut self, _ctx: &mut Ctx, badge: u64, req: Request) -> Reply {
        let (offset, len) = (req.offset as usize, req.len as usize);
        let Some(region) = server::shm(badge).get_mut(offset..offset.saturating_add(len)) else {
            return Reply::Now(Response::err(Status::TooLarge));
        };
        match req.op {
            // Read: fill the client's buffer.
            Op::Read => {
                region.fill(0x5a);
                Reply::Now(Response::ok(len as u64))
            }
            // Write: report the bytes' sum, proving the server sees the client's data.
            Op::Write => {
                let sum: u64 = region.iter().map(|&b| b as u64).sum();
                Reply::Now(Response::ok(sum))
            }
            _ => Reply::Now(Response::err(Status::BadRequest)),
        }
    }
}

/// Times handle requests to `ipc-server`: a 0-byte read, a 64 KiB read through the
/// shared region, and checks that a write reaches the server.
fn ipc_client() -> i64 {
    const ROUNDS: u32 = 10_000;
    let server = libos::connected();
    let time = |len: usize, rounds: u32| {
        let start = libos::now();
        for _ in 0..rounds {
            if server.read(0, len) != Ok(len) {
                return None;
            }
        }
        Some((libos::now() - start).as_nanos() as u64 / rounds as u64)
    };
    let (Some(empty), Some(big)) = (time(0, ROUNDS), time(abi::SHM_CONNECT_SIZE, ROUNDS / 10))
    else {
        eprintln!("ipc-client: read failed");
        return 1;
    };
    let shm = libos::connect_shm();
    if shm.iter().any(|&b| b != 0x5a) {
        eprintln!("ipc-client: read data wrong");
        return 1;
    }
    shm[..4].copy_from_slice(&[1, 2, 3, 4]);
    if server.write(0, 4) != Ok(10) {
        eprintln!("ipc-client: write not seen by the server");
        return 1;
    }
    println!("METRIC read_0_ns={empty}");
    println!("METRIC read_64k_ns={big}");
    0
}

/// The earlier demo program: asks for a name, greets, sleeps a second, prints the time.
fn greet() -> i64 {
    println!("What is your name?");
    let mut buf = [0u8; 128];
    let name = match libos::read_line(&mut buf) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("echo: {e:?}");
            return 1;
        }
    };
    println!("Hello, {name}!");
    let before = libos::now();
    if libos::sleep(Duration::from_secs(1)).is_err() {
        return 1;
    }
    let slept = (libos::now() - before).as_millis();
    let secs = libos::wall_clock().unwrap_or(0);
    let (h, m, s) = (secs / 3600 % 24, secs / 60 % 60, secs % 60);
    println!("Slept {slept} ms. Time now: {h:02}:{m:02}:{s:02} UTC");
    0
}

/// Counts typed characters until a line `end` (1,000 characters typed in a row,
/// none lost).
fn typing() -> i64 {
    println!("Type, then a line with: end");
    let mut buf = [0u8; 256];
    let mut total = 0;
    loop {
        match libos::read_line(&mut buf) {
            Ok("end") => break,
            Ok(line) => total += line.len(),
            Err(e) => {
                eprintln!("typing: {e:?}");
                return 1;
            }
        }
    }
    println!("typed {total} chars");
    0
}

/// Starts three children and waits for each (it demo).
fn parent() -> i64 {
    let mut pids = [0; 3];
    for (i, pid) in pids.iter_mut().enumerate() {
        let code = alloc::format!("{}", i + 1);
        match libos::spawn("exit", &[&code]) {
            Ok(p) => *pid = p,
            Err(e) => {
                eprintln!("parent: spawn: {e:?}");
                return 1;
            }
        }
    }
    for pid in pids {
        match libos::wait(pid) {
            Ok(code) => println!("parent: child {pid} exited with {code}"),
            Err(e) => eprintln!("parent: wait {pid}: {e:?}"),
        }
    }
    0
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
