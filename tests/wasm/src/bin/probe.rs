//! The WASI calls `run` offers, and one it does not (every call of Preview 1 is
//! offered; `fd_dup`, of an older draft, is not: ENOSYS).
use std::time::{Instant, SystemTime, UNIX_EPOCH};

fn main() {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    println!("wall clock: {}", if secs > 1_700_000_000 { "ok" } else { "wrong" });
    let t = Instant::now();
    let mut x = 0u64;
    for i in 0..200_000u64 {
        x = x.wrapping_mul(31).wrapping_add(i);
    }
    println!("monotonic: {}", if t.elapsed().as_nanos() > 0 { "ok" } else { "wrong" });
    let mut seed = [0u8; 16];
    let random = getrandom(&mut seed);
    println!("random: {}", if random && seed != [0; 16] { "ok" } else { "wrong" });
    println!("env HOME: {}", std::env::var("HOME").unwrap_or_default());
    eprintln!("to stderr ({x})");
    match std::fs::File::open("/etc/hostname") {
        Ok(_) => println!("open: unexpected success"),
        Err(e) => println!("open: error {}", e.raw_os_error().map_or(-1, |c| c)),
    }
    println!("sched_yield: {}", sched_yield());
    println!("fd_dup: {}", fd_dup());
}

/// Offered since 0.
fn sched_yield() -> i32 {
    #[link(wasm_import_module = "wasi_snapshot_preview1")]
    unsafe extern "C" {
        #[link_name = "sched_yield"]
        fn wasi_sched_yield() -> i32;
    }
    // SAFETY: takes no arguments; returns an errno.
    unsafe { wasi_sched_yield() }
}

/// A call `run` does not offer (not in Preview 1): it must answer ENOSYS (52), not end the
/// module.
fn fd_dup() -> i32 {
    #[link(wasm_import_module = "wasi_snapshot_preview1")]
    unsafe extern "C" {
        #[link_name = "fd_dup"]
        fn wasi_fd_dup(fd: u32, out: *mut u32) -> i32;
    }
    let mut out = 0u32;
    // SAFETY: `out` is valid for one u32.
    unsafe { wasi_fd_dup(1, &mut out) }
}

/// random_get through std's HashMap seed would hide it: call it directly.
fn getrandom(buf: &mut [u8]) -> bool {
    #[link(wasm_import_module = "wasi_snapshot_preview1")]
    unsafe extern "C" {
        fn random_get(buf: *mut u8, len: usize) -> i32;
    }
    // SAFETY: `buf` is valid for `len` bytes; random_get writes at most that many.
    unsafe { random_get(buf.as_mut_ptr(), buf.len()) == 0 }
}
