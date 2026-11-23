//! `tick.wasm <name> <secs>`, a well-behaved module: sleeps a second at a time for
//! `secs` seconds, then says it is done. Ten modules run together while `crash.wasm` fails
//! beside them; each tick must finish on time.
use std::time::{Duration, Instant};

fn main() {
    let mut args = std::env::args().skip(1);
    let name = args.next().unwrap_or_default();
    let secs: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(10);
    let start = Instant::now();
    for _ in 0..secs {
        std::thread::sleep(Duration::from_secs(1));
    }
    println!("tick {name}: done, {secs} s in {} ms", start.elapsed().as_millis());
}
