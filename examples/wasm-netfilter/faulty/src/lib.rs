//! For seOS's tests: a plugin that fails on purpose. Config `trap`: it traps on its
//! first batch; `loop`: it never returns from its first batch (the CPU limit ends it).
#![no_std]

use netfilter::{PASS, Packet};

static mut MODE: u8 = 0;

fn configure(text: &str) -> bool {
    let mode = match text.trim() {
        "trap" => 1,
        "loop" => 2,
        _ => return false,
    };
    // SAFETY: one call at a time (the host's).
    unsafe { MODE = mode };
    true
}

#[allow(clippy::empty_loop)]
fn decide(_p: &Packet, _now_us: u64) -> u8 {
    // SAFETY: as in `configure`.
    match unsafe { MODE } {
        1 => core::arch::wasm32::unreachable(),
        2 => loop {
            core::hint::black_box(());
        },
        _ => PASS,
    }
}

netfilter::export!(configure, decide);
