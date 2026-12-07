//! `crash.wasm <how>`, a module that fails on purpose. Each way must end this module
//! only: the SSH session, the other modules and the services go on.
//!   oob    reads far outside its memory (trap)
//!   loop   loops for ever without input or output (stopped by its CPU limit)
//!   clock  loops for ever reading the clock (no input or output either)
//!   stack  recurses without end (call stack exhausted)
//!   alloc  allocates until its memory limit (abort)
use std::hint::black_box;

#[allow(unconditional_recursion)]
fn deeper(n: u64) -> u64 {
    // Not a tail call: each frame stays.
    black_box(deeper(black_box(n + 1))) + 1
}

fn main() {
    let how = std::env::args().nth(1).unwrap_or_default();
    println!("crash: {how}");
    match how.as_str() {
        "oob" => {
            let p = black_box(0xffff_fff0usize) as *const u64;
            // SAFETY: none; the point is the trap.
            println!("{}", unsafe { p.read_volatile() });
        }
        "loop" => {
            let mut x = 0u64;
            loop {
                x = black_box(x.wrapping_add(1));
            }
        }
        "clock" => loop {
            black_box(std::time::Instant::now());
        },
        "stack" => println!("{}", deeper(0)),
        "alloc" => {
            let mut keep: Vec<Vec<u8>> = Vec::new();
            loop {
                keep.push(vec![1u8; 1 << 20]);
                black_box(&keep);
                // how far it got before the limit (the engine's own growth may stop it early).
                if keep.len() % 4 == 0 { eprintln!("crash: alloc {} MiB", keep.len()); }
            }
        }
        _ => {
            eprintln!("usage: crash oob|loop|clock|stack|alloc");
            std::process::exit(2);
        }
    }
}
