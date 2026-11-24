//! ADR-43: clocks, sleeping (a pollable), the environment and stderr for a WASI
//! Preview 2 component (built for wasm32-wasip2).
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn main() {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    println!("wall clock: {}", if secs > 1_700_000_000 { "ok" } else { "wrong" });
    let t = Instant::now();
    std::thread::sleep(Duration::from_millis(50));
    let slept = t.elapsed();
    println!("sleep: {}", if slept >= Duration::from_millis(50) && slept < Duration::from_secs(2) { "ok" } else { "wrong" });
    println!("env HOME: {}", std::env::var("HOME").unwrap_or_default());
    eprintln!("to stderr");
}
