//! Sample and test programs, one multi-call binary (ADR-11): the program name
//! (first argument) picks the command.
#![no_std]
#![no_main]

use core::ptr;

use rt::sys::{seL4_MessageInfo, seL4_Word};
use rt::{abi, println};

rt::entry!(main);

fn main(args: rt::Args) -> i64 {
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
        "pause" => rt::pause(),
        "ipc-server" => ipc_server(),
        "ipc-client" => ipc_client(),
        name => {
            println!("demo: unknown program {name}");
            127
        }
    }
}

/// Prints `1..=n`, one number about every 100 ms (busy waiting: no timer service yet).
fn counter(n: u64) -> i64 {
    let step = rt::counter_hz() / 10;
    for i in 1..=n {
        let until = rt::counter() + step;
        while rt::counter() < until {
            core::hint::spin_loop();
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

/// Grows the heap 64 KiB at a time until init refuses, touching every page.
fn hog() -> i64 {
    const STEP: usize = 64 << 10;
    let mut total = 0;
    while let Some(p) = rt::grow(STEP) {
        // SAFETY: init mapped STEP fresh bytes at p.
        unsafe { ptr::write_bytes(p, 0xa5, STEP) };
        total += STEP;
    }
    println!("hog: out of memory after {} KiB", total / 1024);
    0
}

/// Writes a value into its own heap at HEAP_BASE, then waits to be killed.
fn keep() -> ! {
    let p = rt::grow(abi::PAGE).expect("heap") as *mut u64;
    // SAFETY: one fresh page at p.
    unsafe { p.write_volatile(0x5ec2e7) };
    rt::pause()
}

fn ipc_server() -> ! {
    let ep = abi::CAP_HANDLES as seL4_Word;
    let ipc = rt::ipc_buffer();
    let (mut info, _) = ipc.seL4_Recv(ep, ());
    loop {
        // Echo MR0 + 1 back: the message stays in registers (fastpath, ADR-13).
        ipc.msg[0] += 1;
        (info, _) = ipc.seL4_ReplyRecv(ep, info, ());
    }
}

/// Times `seL4_Call` + `seL4_ReplyRecv` round trips to `ipc-server`.
fn ipc_client() -> i64 {
    const ROUNDS: u64 = 100_000;
    let ep = abi::CAP_HANDLES as seL4_Word;
    let ipc = rt::ipc_buffer();
    let info = seL4_MessageInfo::new(0, 0, 0, 1);
    let start = rt::counter();
    for i in 0..ROUNDS {
        ipc.msg[0] = i as seL4_Word;
        ipc.seL4_Call(ep, info.clone());
        if ipc.msg[0] != i as seL4_Word + 1 {
            println!("ipc-client: wrong reply");
            return 1;
        }
    }
    let ticks = rt::counter() - start;
    let ns = ticks * 1_000_000_000 / rt::counter_hz() / ROUNDS;
    println!("METRIC ipc_roundtrip_ns={ns}");
    0
}
