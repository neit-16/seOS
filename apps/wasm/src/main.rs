//! `run app.wasm [args]` (also `wasm`; ADR-36): runs a WebAssembly module with the
//! `wasmi` interpreter, in this process of its own, with a minimal WASI Preview 1: output to
//! stdout and stderr, arguments, environment, clocks, random bytes, exit. Other WASI calls
//! answer `ENOSYS`. A module that traps ends this command only, with code 134.
//!
//! ADR-37: files in the directories it is given (`files.rs`), from its manifest
//! (`app.toml` beside `app.wasm`) or, without one, from `--dir` and `--env`.
//!
//! ADR-38: sockets, by the manifest's `net` rules or `--net`; none without.
//!
//! ADR-40: all 46 calls of WASI Preview 1; SIMD; as many functions as the module's
//! memory allows (`limits`).
//!
//! ADR-42: the WASI layer is `wasi.rs` and `files.rs`, shared with `/bin/aot`
//! (`bin/aot.rs`, Wasmtime); `engine` below names `wasmi`'s types for them.
#![no_std]
#![no_main]

extern crate alloc;

mod files;
mod netfilter;
mod spec;
mod spec_wasmi;
mod wasi;

use sandbox::module as limits;

use alloc::string::String;

use libos::eprintln;
use wasmi::{Config, Engine, ExternType, Linker, Module, Store, Val};

use wasi::{ENOSYS, OFFERED, WASI, Wasi, define_wasi};

libos::entry!(main);

/// `wasmi`'s types, as `wasi.rs` and `files.rs` use them.
mod engine {
    pub use wasmi::{Caller, Instance, Linker, Memory, Store, StoreLimits, StoreLimitsBuilder};
    pub type LinkError = wasmi::errors::LinkerError;
    pub type Error = wasmi::Error;

    /// What `proc_exit` returns to end the module with `code`.
    pub fn exit(code: i32) -> Error {
        wasmi::Error::i32_exit(code)
    }

    /// The memory `run` kept once the module was instantiated: none for a start function's
    /// calls, as on `/bin/aot` (the engines must answer alike).
    pub fn memory(caller: &Caller<'_, crate::Wasi>) -> Option<Memory> {
        caller.data().memory
    }
}

fn main(args: libos::Args) -> i64 {
    let argv: alloc::vec::Vec<&str> = args.iter().collect();
    if argv.get(1) == Some(&"--fuzz") {
        let num = |i: usize, d: u64| argv.get(i).and_then(|v| v.parse().ok()).unwrap_or(d);
        return fuzz(num(2, 60), num(3, 1));
    }
    if argv.get(1) == Some(&"--netfilter") {
        return run_netfilter(&argv[2..]);
    }
    // a WebAssembly specification test file (`spec.rs`).
    if let (Some(&"--spec"), Some(dir)) = (argv.get(1), argv.get(2)) {
        libos::prefer_large_pages();
        let _ = libos::nice(wasi::NICE);
        return match spec_wasmi::Wasmi::new() {
            Ok(mut e) => spec::run(dir, &mut e),
            Err(e) => {
                eprintln!("wasm --spec: {e}");
                2
            }
        };
    }
    wasi::main(args, sandbox::Engine::Wasmi, run)
}

/// ADR-44: `wasm --netfilter ...`: a packet-filter plugin on `wasmi`.
fn run_netfilter(argv: &[&str]) -> i64 {
    let o = match netfilter::options(argv) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let _ = libos::nice(wasi::NICE);
    let r = (|| {
        let bytes = libos::fs::read(&o.path).map_err(|e| alloc::format!("{e:?}"))?;
        limits::check(&bytes, limits::max_functions(16))?;
        let engine = engine();
        let module =
            Module::new(&engine, &bytes[..]).map_err(|e| alloc::format!("bad module: {e}"))?;
        let mut store = Store::new(&engine, netfilter::state(&o.path));
        store.limiter(|s| &mut s.limits);
        let mut linker = Linker::<Wasi>::new(&engine);
        netfilter::define(&mut linker).map_err(|e| alloc::format!("{e}"))?;
        let instance = linker
            .instantiate_and_start(&mut store, &module)
            .map_err(|e| alloc::format!("{e}"))?;
        netfilter::serve(&mut store, &instance, &o, &mut |f| f())
    })();
    netfilter::exit(&o.path, r)
}

/// Loads, links and starts the module; its exit code, or what went wrong (`trap: ...` when
/// it trapped).
fn run(path: &str, state: Wasi, mib: u32) -> Result<i64, String> {
    let bytes = &libos::fs::read(path).map_err(|e| alloc::format!("{e:?}"))?[..];
    let max_functions = limits::max_functions(mib);
    let engine = engine();
    if !bytes.starts_with(b"\0asm") {
        return Err(String::from("not a WebAssembly module"));
    }
    limits::check(bytes, max_functions).map_err(|e| alloc::format!("{}{e}", wasi::CANNOT_TAKE))?;
    let module = Module::new(&engine, bytes).map_err(|e| {
        alloc::format!(
            "{}bad module: {}",
            wasi::CANNOT_TAKE,
            alloc::format!("{e}").replace('\n', " ")
        )
    })?;
    let fuel = state.fuel;
    // the module's memory takes what it asked for at once (vendor/wasmi_core).
    wasmi_core::GROWTH_RESERVATION.store(state.reserve, core::sync::atomic::Ordering::Relaxed);
    let mut store = Store::new(&engine, state);
    store.limiter(|s| &mut s.limits);
    store.set_fuel(fuel).map_err(|e| alloc::format!("{e}"))?;
    let mut linker = Linker::<Wasi>::new(&engine);
    define_wasi(&mut linker).map_err(|e| alloc::format!("{e}"))?;
    files::define(&mut linker).map_err(|e| alloc::format!("{e}"))?;
    // WASI calls this interpreter does not offer: ENOSYS (or a trap for other shapes), so a
    // module that only imports them still runs.
    for import in module.imports() {
        if let ExternType::Func(ty) = import.ty()
            && import.module() == WASI
            && !OFFERED.contains(&import.name())
            && !files::NAMES.contains(&import.name())
        {
            let returns_errno = ty.results() == [wasmi::ValType::I32];
            let name = String::from(import.name());
            linker
                .func_new(WASI, import.name(), ty.clone(), move |_, _, results| {
                    if returns_errno {
                        results[0] = Val::I32(ENOSYS);
                        Ok(())
                    } else {
                        Err(wasmi::Error::new(alloc::format!("{name} is not supported")))
                    }
                })
                .map_err(|e| alloc::format!("{e}"))?;
        }
    }
    let instance = linker.instantiate_and_start(&mut store, &module);
    // a start function's `proc_exit` ends the module with
    // its code (it ended with 1 and an empty message).
    let instance = match instance {
        Ok(i) => i,
        Err(e) => {
            return match ended(&e) {
                Some(code) => Ok(code as i64),
                None => Err(alloc::format!("trap: {e}")),
            };
        }
    };
    store.data_mut().memory = instance.get_memory(&store, "memory");
    let start = instance
        .get_typed_func::<(), ()>(&store, "_start")
        .map_err(|_| String::from("no _start function"))?;
    match start.call(&mut store, ()) {
        Ok(()) => Ok(0),
        Err(e) => match ended(&e) {
            Some(code) => Ok(code as i64),
            None => Err(alloc::format!("trap: {e}")),
        },
    }
}

/// `wasm --fuzz <secs> <seed>` (`cargo xtask fuzz wasm`): broken copies of
/// `hello.wasm` (bytes flipped, overwritten, cut, inserted, or random after a good header) to
/// the loader for `secs`; it must refuse them, never panic or hang.
fn fuzz(secs: u64, seed: u64) -> i64 {
    let Ok(base) = libos::fs::read("/usr/share/wasm/hello.wasm") else {
        eprintln!("FUZZ wasm: FAIL (no /usr/share/wasm/hello.wasm)");
        return 1;
    };
    let mut x = seed | 1;
    let mut rand = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let end = libos::now() + core::time::Duration::from_secs(secs);
    let (mut tried, mut accepted) = (0u64, 0u64);
    while libos::now() < end {
        let mut m = if tried % 16 == 15 {
            let mut r = b"\0asm\x01\0\0\0".to_vec();
            r.extend((0..rand() % 512).map(|_| rand() as u8));
            r
        } else {
            base.clone()
        };
        for _ in 0..1 + rand() % 8 {
            let at = (rand() as usize) % m.len().max(1);
            match rand() % 5 {
                0 => m[at] ^= 1 << (rand() % 8),
                1 => m[at] = rand() as u8,
                2 => m.truncate(at.max(8)),
                3 => m.insert(at, rand() as u8),
                _ => {
                    let n = (rand() as usize % 64).min(m.len() - at);
                    let chunk = m[at..at + n].to_vec();
                    m.splice(at..at, chunk);
                }
            }
        }
        tried += 1;
        // A new engine each time: an engine keeps every module's compiled code until it goes.
        // The highest limit any module may have.
        if limits::check(&m, limits::FUNCTIONS_MAX).is_ok()
            && Module::new(&engine(), &m[..]).is_ok()
        {
            accepted += 1;
        }
    }
    libos::println!(
        "FUZZ wasm: PASS ({tried} broken modules, {accepted} still valid, none crashed)"
    );
    0
}

/// The interpreter. The limits for untrusted modules are `limits::check`'s (wasmi's strict
/// ones, but the number of functions follows the module's memory:). Every proposal
/// wasmi has standardized is on, SIMD and relaxed SIMD among them (feature `simd`).
fn engine() -> Engine {
    let mut config = Config::default();
    // the CPU limit (`refuel`).
    config.consume_fuel(true);
    config
        .wasm_custom_page_sizes(true)
        .wasm_wide_arithmetic(true);
    Engine::new(&config)
}

/// `proc_exit`'s code, if that is how the module ended.
fn ended(e: &wasmi::Error) -> Option<i32> {
    e.i32_exit_status()
}
