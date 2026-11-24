//! CPU benchmarks: crates/cpubench as a WebAssembly module; the native
//! command `cpubench` (apps/bench) runs the same source. `CPU_ENGINE` names the engine in its
//! lines (`wasmi` when unset: /bin/wasm).
fn main() {
    let only = std::env::args().nth(1).unwrap_or_default();
    let engine = std::env::var("CPU_ENGINE").unwrap_or_else(|_| "wasmi".into());
    let t = std::time::Instant::now();
    let now = || t.elapsed().as_micros() as u64;
    if !cpubench::run(&engine, &only, now, |a| print!("{a}")) {
        eprintln!("cpu: no kernel {only}");
        std::process::exit(2);
    }
}
