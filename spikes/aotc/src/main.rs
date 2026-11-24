//! `aotc [--fuel] in.wasm out.cwasm`: precompiles for aarch64 seOS with the settings
//! spikes/aot's engine uses (no signals: explicit bounds checks; no virtual memory).
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let fuel = args.iter().any(|a| a == "--fuel");
    let files: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();
    let [input, output] = files[..] else {
        eprintln!("usage: aotc [--fuel] in.wasm out.cwasm");
        std::process::exit(2);
    };
    let mut c = wasmtime::Config::new();
    // What target-lexicon makes of seOS's target name: the engine there checks it.
    c.target("aarch64-sel4").unwrap();
    c.signals_based_traps(false);
    c.memory_reservation(0);
    c.memory_guard_size(0);
    c.memory_reservation_for_growth(0);
    // seOS's engine has no virtual memory: no copy-on-write images either.
    c.memory_init_cow(false);
    c.consume_fuel(fuel);
    let engine = wasmtime::Engine::new(&c).unwrap();
    let wasm = std::fs::read(input).unwrap();
    let t = std::time::Instant::now();
    let out = engine.precompile_module(&wasm).unwrap();
    eprintln!(
        "aotc: {} -> {} bytes in {:?}",
        wasm.len(),
        out.len(),
        t.elapsed()
    );
    std::fs::write(output, out).unwrap();
}
