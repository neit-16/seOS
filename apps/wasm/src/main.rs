//! `run app.wasm [args]` (also `wasm`; ADR-36): runs a WebAssembly module with the
//! `wasmi` interpreter, in this process of its own, with a minimal WASI Preview 1: output to
//! stdout and stderr, arguments, environment, clocks, random bytes, exit. Other WASI calls
//! answer `ENOSYS`. A module that traps ends this command only, with code 134.
//!
//! ADR-37: files in the directories it is given (`files.rs`), from its manifest
//! (`app.toml` beside `app.wasm`) or, without one, from `--dir` and `--env`.
//!
//! ADR-38: sockets, by the manifest's `net` rules or `--net`; none without.
#![no_std]
#![no_main]

extern crate alloc;

mod files;

use alloc::string::String;
use alloc::vec::Vec;

use libos::eprintln;
use wasmi::{
    Caller, Config, EnforcedLimits, Engine, Extern, ExternType, Linker, Memory, Module, Store,
    StoreLimits, StoreLimitsBuilder, Val,
};

libos::entry!(main);

const WASI: &str = "wasi_snapshot_preview1";
/// WASI errno values.
const SUCCESS: i32 = 0;
const EBADF: i32 = 8;
const EFAULT: i32 = 21;
const EINVAL: i32 = 28;
const ENOSYS: i32 = 52;
/// The exit code of a module that trapped (as an abort would).
const TRAPPED: i64 = 134;
/// The exit code of a module stopped by its CPU limit (as Unix's SIGXCPU would).
const OUT_OF_FUEL: i64 = 152;
/// Instructions a module may run without input or output, in millions, unless its manifest or
/// `--fuel` says otherwise: about 30 s of computing on the reference machine
/// (measured: 3,000 million in 1.0 s, Apple M1 under QEMU with HVF).
const FUEL_DEFAULT_MILLIONS: u64 = 100_000;
/// The WASI calls defined here (`define_wasi`; files in `files::NAMES`); the module's others
/// answer ENOSYS.
const OFFERED: &[&str] = &[
    "args_sizes_get",
    "args_get",
    "environ_sizes_get",
    "environ_get",
    "clock_time_get",
    "random_get",
    "proc_exit",
];
/// A module's linear memory may grow to this much unless its manifest or `--memory` says
/// otherwise (ADR-39).
const MEMORY_DEFAULT_MIB: u32 = sandbox::MEMORY_DEFAULT_MIB;
const USAGE: &str = "usage: run [--dir path[:as]]... [--env NAME[=value]]... [--net 'listen tcp PORT' | 'connect tcp HOST:PORT']... [--memory MiB] [--fuel millions] <module.wasm> [args]";

struct Wasi {
    /// Fuel for each burst: refilled on every input or output (`refuel`).
    fuel: u64,
    args: Vec<String>,
    env: Vec<String>,
    limits: StoreLimits,
    files: files::Files,
}

/// Steps below the other programs (priority 60) a module runs, so that one that loops cannot
/// take the CPU from `sshd`, the shell or other programs.
const NICE: u8 = 10;

fn main(args: libos::Args) -> i64 {
    // The interpreter and a module take more than 2 MiB: large pages save init's CSlots.
    libos::prefer_large_pages();
    let _ = libos::nice(NICE);
    let argv: Vec<&str> = args.iter().collect();
    if argv.get(1) == Some(&"--fuzz") {
        let num = |i: usize, d: u64| argv.get(i).and_then(|v| v.parse().ok()).unwrap_or(d);
        return fuzz(num(2, 60), num(3, 1));
    }
    // Options before the module: what it is given when it has no manifest.
    let (mut cli, mut i, mut given) = (sandbox::Grants::default(), 1, false);
    while let Some(&opt) = argv.get(i).filter(|a| a.starts_with("--")) {
        let Some(&value) = argv.get(i + 1) else {
            eprintln!("{USAGE}");
            return 2;
        };
        match opt {
            "--dir" => match sandbox::dir_grant(value) {
                Ok(d) => cli.dirs.push(d),
                Err(e) => {
                    eprintln!("run: {e}");
                    return 2;
                }
            },
            "--env" => cli.env.push(String::from(value)),
            "--memory" => match value.parse() {
                Ok(mib) if (1..=sandbox::MEMORY_MAX_MIB).contains(&mib) => {
                    cli.memory_mib = Some(mib)
                }
                _ => {
                    eprintln!("run: --memory is 1..{} (MiB)", sandbox::MEMORY_MAX_MIB);
                    return 2;
                }
            },
            "--fuel" => match value.parse() {
                Ok(n) => cli.fuel_millions = Some(n),
                Err(_) => {
                    eprintln!("run: --fuel is a number of millions of instructions (0: no limit)");
                    return 2;
                }
            },
            "--net" => match sandbox::net_rule(value) {
                Ok(r) => cli.net.push(r),
                Err(e) => {
                    eprintln!("run: {e}");
                    return 2;
                }
            },
            _ => {
                eprintln!("{USAGE}");
                return 2;
            }
        }
        given = true;
        i += 2;
    }
    let Some(&path) = argv.get(i) else {
        eprintln!("{USAGE}");
        return 2;
    };
    let bytes = match libos::fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("run: {path}: {e:?}");
            return 1;
        }
    };
    let manifest = manifest_of(path);
    let has_manifest = matches!(manifest, Ok(Some(_)));
    let grants = match manifest {
        Ok(Some(_)) if given => {
            eprintln!(
                "run: {path}: its manifest decides what it is given (no --dir, --env, --net, --memory or --fuel)"
            );
            return 2;
        }
        Ok(Some(m)) => m,
        Ok(None) => cli,
        Err(e) => {
            eprintln!("run: {e}");
            return 1;
        }
    };
    // Without a manifest or `--env`, the caller's whole environment (as).
    let env = if !given && !has_manifest {
        libos::vars()
            .map(|(k, v)| alloc::format!("{k}={v}"))
            .collect()
    } else {
        grants
            .env
            .iter()
            .filter_map(|e| match e.split_once('=') {
                Some(_) => Some(e.clone()),
                None => libos::var(e).map(|v| alloc::format!("{e}={v}")),
            })
            .collect()
    };
    let mib = grants.memory_mib.unwrap_or(MEMORY_DEFAULT_MIB);
    // Memory asked for by name is taken now (it stays in this process's heap for the module):
    // a module that cannot have it does not start, rather than fail later.
    if grants.memory_mib.is_some() {
        let mut room: Vec<u8> = Vec::new();
        if room.try_reserve_exact((mib as usize) << 20).is_err() {
            let free = libos::sys::meminfo().map_or(0, |m| m.free >> 20);
            eprintln!(
                "run: {path}: wants {mib} MiB of memory; not that much is free for it ({free} MiB free in all)"
            );
            return 1;
        }
    }
    let fuel = match grants.fuel_millions.unwrap_or(FUEL_DEFAULT_MILLIONS) {
        0 => u64::MAX,
        m => m.saturating_mul(1_000_000),
    };
    let files = files::Files::new(grants);
    let state = Wasi {
        fuel,
        // The module's own argv: its path first, as a command's name.
        args: argv[i..].iter().map(|&a| String::from(a)).collect(),
        env,
        limits: StoreLimitsBuilder::new()
            .memory_size((mib as usize) << 20)
            .build(),
        files,
    };
    match run(&bytes, state) {
        Ok(code) => code,
        Err(e) if e.contains("fuel") => {
            eprintln!(
                "run: {path}: stopped: {} million instructions without input or output (its CPU limit: fuel_millions, --fuel)",
                fuel / 1_000_000
            );
            OUT_OF_FUEL
        }
        Err(e) => {
            eprintln!("run: {path}: {e}");
            if e.starts_with("trap") { TRAPPED } else { 1 }
        }
    }
}

/// The manifest beside `path` (`app.toml` for `app.wasm`), if there is one.
fn manifest_of(path: &str) -> Result<Option<sandbox::Grants>, String> {
    let toml = alloc::format!("{}.toml", path.strip_suffix(".wasm").unwrap_or(path));
    match libos::fs::read_to_string(&toml) {
        Ok(text) => sandbox::manifest(&text)
            .map(Some)
            .map_err(|e| alloc::format!("{toml}: {e}")),
        Err(libos::Error::NotFound) => Ok(None),
        Err(e) => Err(alloc::format!("{toml}: {e:?}")),
    }
}

/// Loads, links and starts the module; its exit code, or what went wrong (`trap: ...` when
/// it trapped).
fn run(bytes: &[u8], state: Wasi) -> Result<i64, String> {
    let engine = engine();
    if !bytes.starts_with(b"\0asm") {
        return Err(String::from("not a WebAssembly module"));
    }
    check_counts(bytes)?;
    let module = Module::new(&engine, bytes)
        .map_err(|e| alloc::format!("bad module: {}", alloc::format!("{e}").replace('\n', " ")))?;
    let fuel = state.fuel;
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
    let instance = linker
        .instantiate_and_start(&mut store, &module)
        .map_err(|e| ended(&e).map_or_else(|| alloc::format!("trap: {e}"), |_| String::new()))?;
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
        if check_counts(&m).is_ok() && Module::new(&engine(), &m[..]).is_ok() {
            accepted += 1;
        }
    }
    libos::println!(
        "FUZZ wasm: PASS ({tried} broken modules, {accepted} still valid, none crashed)"
    );
    0
}

/// Refuses a list section whose entry count is more than its bytes (each entry takes one at
/// least). wasmparser reserves room for the count it reads before reading the entries: an
/// 86-byte import section that claimed 638,280 imports asked for 44 MB, and the allocation
/// failure ended the process (found by `cargo xtask fuzz wasm`).
fn check_counts(bytes: &[u8]) -> Result<(), String> {
    fn leb(b: &[u8], at: &mut usize) -> Option<u64> {
        let (mut v, mut shift) = (0u64, 0);
        loop {
            let byte = *b.get(*at)?;
            *at += 1;
            v |= u64::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                return Some(v);
            }
            shift += 7;
            if shift > 35 {
                return None;
            }
        }
    }
    let mut at = 8;
    while at < bytes.len() {
        let id = bytes[at];
        at += 1;
        let Some(size) = leb(bytes, &mut at) else {
            break;
        };
        let body = at;
        // List sections: type, import, function, table, memory, global, export, element,
        // code, data, tag. Others (custom, start, data count, unknown) are wasmi's to judge.
        if matches!(id, 1..=7 | 9..=11 | 13) {
            let mut c = body;
            if let Some(count) = leb(bytes, &mut c)
                && count > size
            {
                return Err(alloc::format!(
                    "bad module: section {id} claims {count} entries in {size} bytes"
                ));
            }
        }
        at = body.saturating_add(size as usize);
    }
    Ok(())
}

/// The interpreter, with wasmi's limits for untrusted modules (functions, globals, tables,
/// memories, segments, and a floor on function size against compile-time floods).
fn engine() -> Engine {
    let mut config = Config::default();
    config.enforced_limits(EnforcedLimits::strict());
    // the CPU limit (`refuel`).
    config.consume_fuel(true);
    Engine::new(&config)
}

/// `proc_exit`'s code, if that is how the module ended.
fn ended(e: &wasmi::Error) -> Option<i32> {
    e.i32_exit_status()
}

/// A new burst: the module did input or output, so its CPU limit starts again. A module that
/// loops without any (or calling only clocks and the like) runs out.
pub(crate) fn refuel(c: &mut Caller<'_, Wasi>) {
    let fuel = c.data().fuel;
    let _ = c.set_fuel(fuel);
}

fn memory(caller: &Caller<'_, Wasi>) -> Option<Memory> {
    caller.get_export("memory").and_then(Extern::into_memory)
}

/// Writes a list of strings as WASI wants them: pointers at `ptrs`, NUL-ended bytes at `buf`.
fn put_strings(mut c: Caller<'_, Wasi>, list: Vec<String>, ptrs: u32, buf: u32) -> i32 {
    let Some(m) = memory(&c) else { return EFAULT };
    let mut at = buf;
    for (i, s) in list.iter().enumerate() {
        let ok = m
            .write(&mut c, ptrs as usize + i * 4, &at.to_le_bytes())
            .is_ok()
            && m.write(&mut c, at as usize, s.as_bytes()).is_ok()
            && m.write(&mut c, at as usize + s.len(), &[0]).is_ok();
        if !ok {
            return EFAULT;
        }
        at += s.len() as u32 + 1;
    }
    SUCCESS
}

/// Writes how many strings, and their bytes with NULs, at `count` and `size`.
fn put_sizes(mut c: Caller<'_, Wasi>, list: &[String], count: u32, size: u32) -> i32 {
    let Some(m) = memory(&c) else { return EFAULT };
    let bytes: usize = list.iter().map(|s| s.len() + 1).sum();
    let ok = m
        .write(&mut c, count as usize, &(list.len() as u32).to_le_bytes())
        .is_ok()
        && m.write(&mut c, size as usize, &(bytes as u32).to_le_bytes())
            .is_ok();
    if ok { SUCCESS } else { EFAULT }
}

fn define_wasi(l: &mut Linker<Wasi>) -> Result<(), wasmi::errors::LinkerError> {
    l.func_wrap(
        WASI,
        "args_sizes_get",
        |c: Caller<'_, Wasi>, count: u32, size: u32| {
            let list = c.data().args.clone();
            put_sizes(c, &list, count, size)
        },
    )?;
    l.func_wrap(
        WASI,
        "args_get",
        |c: Caller<'_, Wasi>, ptrs: u32, buf: u32| {
            let list = c.data().args.clone();
            put_strings(c, list, ptrs, buf)
        },
    )?;
    l.func_wrap(
        WASI,
        "environ_sizes_get",
        |c: Caller<'_, Wasi>, count: u32, size: u32| {
            let list = c.data().env.clone();
            put_sizes(c, &list, count, size)
        },
    )?;
    l.func_wrap(
        WASI,
        "environ_get",
        |c: Caller<'_, Wasi>, ptrs: u32, buf: u32| {
            let list = c.data().env.clone();
            put_strings(c, list, ptrs, buf)
        },
    )?;
    // Clock 0 is real time (the RTC's seconds), the others the monotonic counter.
    l.func_wrap(
        WASI,
        "clock_time_get",
        |mut c: Caller<'_, Wasi>, id: u32, _precision: u64, out: u32| -> i32 {
            let ns: u64 = match id {
                0 => match libos::wall_clock() {
                    Ok(s) => s * 1_000_000_000,
                    Err(_) => return EINVAL,
                },
                1..=3 => libos::now().as_nanos() as u64,
                _ => return EINVAL,
            };
            let Some(m) = memory(&c) else { return EFAULT };
            match m.write(&mut c, out as usize, &ns.to_le_bytes()) {
                Ok(()) => SUCCESS,
                Err(_) => EFAULT,
            }
        },
    )?;
    l.func_wrap(
        WASI,
        "random_get",
        |mut c: Caller<'_, Wasi>, buf: u32, len: u32| -> i32 {
            let Some(m) = memory(&c) else { return EFAULT };
            let mut data = alloc::vec![0u8; len as usize];
            if libos::random(&mut data).is_err() {
                return ENOSYS;
            }
            match m.write(&mut c, buf as usize, &data) {
                Ok(()) => SUCCESS,
                Err(_) => EFAULT,
            }
        },
    )?;
    l.func_wrap(
        WASI,
        "proc_exit",
        |_: Caller<'_, Wasi>, code: i32| -> Result<(), wasmi::Error> {
            Err(wasmi::Error::i32_exit(code))
        },
    )?;
    Ok(())
}
