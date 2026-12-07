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
    sleepers(pm);
    rescue(pm);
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
            others.iter().fold(
                (r.ram_free(), r.slots_free() + r.slots_in_pieces()),
                |(ram, slots), &o| {
                    let s = r.owner(o);
                    (ram + s.used, slots + s.objects as usize + s.copies as usize)
                },
            )
        })
    };
    let before = total();
    // What init itself holds, and its heap: named in the message if something leaked.
    let mine = || {
        (
            res::with(|r| r.owner(res::ROOT).used),
            crate::heap::mapped(),
        )
    };
    let mine_before = mine();
    let start = counter();
    for _ in 0..1000 {
        assert_eq!(run(pm, "exit", &[]), Exit::Code(0));
    }
    let each = us(counter() - start) / 1000;
    let after = total();
    assert_eq!(
        before,
        after,
        "1000 spawn/exit rounds leaked (ram, slots); init's own RAM and heap: {mine_before:?} -> {:?}",
        mine()
    );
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
    // One pool: 256 ASIDs with patch 3 (8-bit, ADR-17), 512 on the assured kernel (ADR-53).
    let free = taken.len();
    assert!(matches!(free + 2 + pm.servers(), 256 | 512), "{free}");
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

/// it, ADR-39: a process that eats memory takes what is free, gets
/// `OutOfMemory` at the reserve, and gives it all back; nobody else suffers.
fn memory_budget(pm: &mut Processes) {
    let (before, reserved) = res::with(|r| (r.ram_free(), r.reserved_ram()));
    // A program's share is a quarter of what programs may take (ADR-39); its image and stack
    // count in it too: most of it, then.
    let min = (before - reserved) / 5 >> 20;
    let init_used = || res::with(|r| r.owner(res::ROOT).used);
    let init_before = init_used();
    let hog = |pm: &mut Processes| {
        assert_eq!(
            run(pm, "hog", &[&alloc::format!("{min}")]),
            Exit::Code(0),
            "hog got less than {min} MiB"
        );
    };
    hog(pm);
    // The first big program may grow init's own heap (its list of heap frames, for SHRINK):
    // that stays, as init's heap does. Everything else comes back, now and every time.
    let (after, init_after) = (res::with(|r| r.ram_free()), init_used());
    assert_eq!(
        after + (init_after - init_before),
        before,
        "hog's memory not returned (init's heap grew {} bytes)",
        init_after - init_before
    );
    hog(pm);
    assert_eq!(
        res::with(|r| r.ram_free()),
        after,
        "hog's memory not returned the second time"
    );
    assert_eq!(run(pm, "hello", &[]), Exit::Code(0));
    log::info!(
        "memory: hog took at least {min} MiB twice, stopped at its share (reserve {} MiB); init's heap grew {} KiB",
        reserved >> 20,
        (init_after - init_before) >> 10
    );
}

/// ADR-50: a client killed while a passive server works on its request, on the
/// client's scheduling context. `init` gives the server its own; it serves the next client.
fn rescue(pm: &mut Processes) {
    use core::sync::atomic::Ordering::Relaxed;
    let before = crate::process::RESCUES.load(Relaxed);
    let server = pm
        .spawn("ipc-server", &[], None, Priority::Focus)
        .expect("ipc-server");
    let slow = pm
        .spawn("ipc-slow", &[], Some(server), Priority::Focus)
        .expect("ipc-slow");
    // `counter 1` sleeps 100 ms: the server is then 100 ms into the 300 ms request.
    assert_eq!(run(pm, "counter", &["1"]), Exit::Code(0));
    pm.kill(slow);
    assert_eq!(
        crate::process::RESCUES.load(Relaxed),
        before + 1,
        "no server rescued"
    );
    // The next client's request is served (after the rest of the first: no benchmark here).
    let next = pm
        .spawn("ipc-slow", &[], Some(server), Priority::Focus)
        .expect("ipc-slow");
    assert_eq!(pm.wait(next), Exit::Code(0));
    pm.kill(server);
    log::info!("rescue: a client killed in a passive server's request; the server served the next");
}

/// more programs sleeping at once than `devices` has reply objects (32). `counter 1`
/// sleeps 100 ms and ends 1 if `sleep` failed.
fn sleepers(pm: &mut Processes) {
    const N: usize = 48;
    let start = counter();
    let pids: Vec<Pid> = (0..N)
        .map(|_| spawn(pm, "counter", &["1"], Priority::Focus))
        .collect();
    let failed = pids
        .iter()
        .filter(|&&p| pm.wait(p) != Exit::Code(0))
        .count();
    assert_eq!(
        failed, 0,
        "{N} programs sleeping at once: {failed} sleeps failed"
    );
    log::info!(
        "{N} programs sleeping at once: each slept 100 ms ({} us in all)",
        us(counter() - start)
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
