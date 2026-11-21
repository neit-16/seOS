//! Boot-time tests of the process manager. Panics on the first failure.

extern crate alloc;

use alloc::vec::Vec;

use resource::Slot;
use sel4::TranslationTableObjectType;

use crate::kernel::cap;
use crate::process::{Exit, Pid, Priority, Processes, SpawnError};
use crate::res::{self, TEST};
use crate::{counter, counter_hz};

fn us(ticks: u64) -> u64 {
    ticks * 1_000_000 / counter_hz()
}

fn spawn(pm: &mut Processes, name: &str, args: &[&str], prio: Priority) -> Pid {
    pm.spawn(name, args, None, prio)
        .unwrap_or_else(|e| panic!("spawn {name}: {e:?}"))
}

fn run(pm: &mut Processes, name: &str, args: &[&str]) -> Exit {
    let pid = spawn(pm, name, args, Priority::Focus);
    pm.wait(pid)
}

pub fn run_all(pm: &mut Processes) {
    exit_codes(pm);
    process_cost(pm);
    spawn_exit_churn(pm);
    concurrent(pm);
    asid_limit(pm);
    faults(pm);
    scheduling(pm);
    memory_budget(pm);
    ipc_benchmark(pm);
    assert_eq!(pm.alive(), 0, "processes left behind");
    log::info!("PROCESS TESTS: PASS");
}

/// `init` gets the exit code.
fn exit_codes(pm: &mut Processes) {
    assert_eq!(run(pm, "hello", &[]), Exit::Code(0));
    assert_eq!(run(pm, "exit", &["42"]), Exit::Code(42));
    assert!(matches!(
        pm.spawn("nope", &[], None, Priority::Focus),
        Err(SpawnError::NoSuchProgram)
    ));
    log::info!("exit codes: hello 0, exit 42; unknown program refused");
}

/// RAM a minimal process costs (TCB, CNode, page tables, stack, IPC buffer, image).
fn process_cost(pm: &mut Processes) {
    let pid = spawn(pm, "pause", &[], Priority::Focus);
    let ram = pm.ram(pid).expect("alive");
    pm.kill(pid);
    assert!(
        ram <= 256 << 10,
        "a process costs {ram} bytes (budget 256 KiB)"
    );
    crate::out!("METRIC process_ram_bytes={ram}");
    log::info!("process cost: {} KiB", ram >> 10);
}

/// 1,000 spawn/exit rounds give back every byte and every slot.
fn spawn_exit_churn(pm: &mut Processes) {
    // One warm-up round: untyped pieces split off then keep their slots (no merging).
    assert_eq!(run(pm, "exit", &[]), Exit::Code(0));
    // Free plus what the processes already running hold: they keep running meanwhile, and one
    // that takes memory then (net's heap after its NTP answer: 16 frames) is not a leak
    //. What the exited processes or init keep still shows.
    let others = pm.live_owners();
    let total = || {
        res::with(|r| {
            others
                .iter()
                .fold((r.ram_free(), r.slots_free()), |(ram, slots), &o| {
                    let s = r.owner(o);
                    (ram + s.used, slots + s.objects as usize)
                })
        })
    };
    let before = total();
    let start = counter();
    for _ in 0..1000 {
        assert_eq!(run(pm, "exit", &[]), Exit::Code(0));
    }
    let each = us(counter() - start) / 1000;
    let after = total();
    assert_eq!(before, after, "1000 spawn/exit rounds leaked (ram, slots)");
    crate::out!("METRIC spawn_exit_us={each}");
    log::info!("1000 spawn/exit: no RAM or slot leaked, {each} us each");
}

/// at least 8 processes at once, each with its own PID.
fn concurrent(pm: &mut Processes) {
    let pids: Vec<Pid> = (0..8)
        .map(|_| spawn(pm, "pause", &[], Priority::Background))
        .collect();
    assert_eq!(pm.alive(), 8);
    let mut sorted = pids.clone();
    sorted.dedup();
    assert_eq!(sorted.len(), 8, "PIDs must be unique");
    pids.iter().for_each(|&p| pm.kill(p));
    let next = spawn(pm, "pause", &[], Priority::Background);
    assert!(
        next > *pids.last().unwrap(),
        "PIDs must not be reused at once"
    );
    pm.kill(next);
    log::info!(
        "8 concurrent processes, unique PIDs {}..{}",
        pids[0],
        pids[7]
    );
}

/// it / ADR-17: with 8-bit ASIDs at most 255 address spaces exist; `spawn` then fails cleanly.
fn asid_limit(pm: &mut Processes) {
    let vspace = TranslationTableObjectType::VSpace.blueprint();
    let pool = sel4::init_thread::slot::ASID_POOL.cap();
    let mut taken: Vec<Slot> = Vec::new();
    loop {
        let slot = res::with(|r| r.alloc(TEST, vspace)).expect("VSpace");
        match pool.asid_pool_assign(cap(slot)) {
            Ok(()) => taken.push(slot),
            Err(sel4::Error::DeleteFirst) => {
                res::with(|r| r.free(slot)).expect("free");
                break;
            }
            Err(e) => panic!("ASID assign: {e:?}"),
        }
    }
    let refused = pm.spawn("hello", &[], None, Priority::Focus);
    assert!(
        matches!(refused, Err(SpawnError::TooManyProcesses)),
        "{refused:?}"
    );
    res::with(|r| r.free_owner(TEST)).expect("free VSpaces");
    assert_eq!(run(pm, "hello", &[]), Exit::Code(0));
    // ASID 0 is invalid, init has 1, every server one (ui, devices, fs, net, each card's nic).
    let free = 254 - pm.servers();
    assert_eq!(taken.len(), free);
    log::info!(
        "ASID limit: {free} address spaces besides init and the {} servers; then spawn refused cleanly",
        pm.servers()
    );
}

/// faults are reported and the process is removed; others are not affected.
fn faults(pm: &mut Processes) {
    let keeper = spawn(pm, "keep", &[], Priority::Focus);
    assert_eq!(run(pm, "crash", &[]), Exit::Fault);
    // W^X: a writable page is never executable.
    assert_eq!(run(pm, "wx", &[]), Exit::Fault);
    // Isolation: `keep` has a page at HEAP_BASE; in `peek`'s address space nothing is there.
    assert_eq!(run(pm, "peek", &[]), Exit::Fault);
    assert!(pm.ram(keeper).is_some(), "an unrelated process died");
    pm.kill(keeper);
    log::info!("faults: crash, W^X and isolation faults killed only the faulting process");
}

/// round-robin among equal priorities, and the focused app beats background spinners.
fn scheduling(pm: &mut Processes) {
    let spinners: Vec<Pid> = (0..4)
        .map(|_| spawn(pm, "spin", &[], Priority::Background))
        .collect();
    // Same priority as the spinners: only finishes if the kernel time-slices them.
    let start = counter();
    let rr = spawn(pm, "hello", &[], Priority::Background);
    assert_eq!(pm.wait(rr), Exit::Code(0));
    let rr_us = us(counter() - start);
    // Focus priority: runs at once despite four busy background processes.
    let start = counter();
    assert_eq!(run(pm, "hello", &[]), Exit::Code(0));
    let focus_us = us(counter() - start);
    // Moving a process to the background and back works.
    let p = spinners[0];
    assert!(pm.set_priority(p, Priority::Focus) && pm.set_priority(p, Priority::Background));
    spinners.iter().for_each(|&p| pm.kill(p));
    assert!(
        focus_us < 50_000,
        "focused hello took {focus_us} us with 4 spinners"
    );
    crate::out!("METRIC focus_latency_us={focus_us}");
    log::info!(
        "scheduling: with 4 spinners, background hello {rr_us} us (round-robin), focused hello {focus_us} us"
    );
}

/// a process that eats memory gets `OutOfMemory` from its own pool; nobody else suffers.
fn memory_budget(pm: &mut Processes) {
    let before = res::with(|r| r.ram_free());
    // Nearly the whole pool: its image, stack and IPC pages take the rest.
    let min = (crate::process::PROCESS_LIMIT >> 20) - 1;
    assert_eq!(
        run(pm, "hog", &[&alloc::format!("{min}")]),
        Exit::Code(0),
        "hog got less than {min} MiB of its pool"
    );
    assert_eq!(
        res::with(|r| r.ram_free()),
        before,
        "hog's memory not returned"
    );
    assert_eq!(run(pm, "hello", &[]), Exit::Code(0));
    log::info!(
        "memory budget: hog stopped at its {} MiB pool",
        crate::process::PROCESS_LIMIT >> 20
    );
}

/// handle requests between two programs (fastpath, ADR-13): a 0-byte read and a
/// 64 KiB read through the session's shared region; also checks the parent/child services.
fn ipc_benchmark(pm: &mut Processes) {
    let server = pm
        .spawn("ipc-server", &[], None, Priority::Focus)
        .expect("ipc-server");
    let client = pm
        .spawn("ipc-client", &[], Some(server), Priority::Focus)
        .expect("ipc-client");
    assert_eq!(pm.wait(client), Exit::Code(0));
    pm.kill(server);
    // libos spawn/wait from a program: three children, each waited for.
    assert_eq!(run(pm, "parent", &[]), Exit::Code(0));
    log::info!("ipc: handle benchmark done (METRIC read_* above); spawn/wait from a program ok");
}
