//! The WASI layer both engines share (ADR-42): `run`'s command line and the module's manifest,
//! its limits, and every WASI Preview 1 call but the files and sockets of `files.rs`. Built
//! twice, into `/bin/wasm` (`wasmi`) and `/bin/aot` (Wasmtime), each with its own `engine`
//! module naming the engine's types: a module sees the same calls, rights and limits on both.

use alloc::string::String;
use alloc::vec::Vec;

use libos::eprintln;

use crate::engine::{self, Caller, Linker};
use crate::files;

pub(crate) const WASI: &str = "wasi_snapshot_preview1";
/// WASI errno values.
pub(crate) const SUCCESS: i32 = 0;
pub(crate) const EBADF: i32 = 8;
pub(crate) const EFAULT: i32 = 21;
pub(crate) const EINVAL: i32 = 28;
pub(crate) const ENOSYS: i32 = 52;
/// The exit code of a module that trapped (as an abort would).
pub(crate) const TRAPPED: i64 = 134;
/// The exit code of a module stopped by its CPU limit (as Unix's SIGXCPU would).
pub(crate) const OUT_OF_FUEL: i64 = 152;
/// Instructions a module may run without input or output, in millions, unless its manifest or
/// `--fuel` says otherwise: about 30 s of computing on the reference machine
/// (measured: 3,000 million in 1.0 s, Apple M1 under QEMU with HVF).
pub(crate) const FUEL_DEFAULT_MILLIONS: u64 = 100_000;
/// The WASI calls defined here (`define_wasi`; files in `files::NAMES`); the module's others
/// answer ENOSYS.
pub(crate) const OFFERED: &[&str] = &[
    "args_sizes_get",
    "args_get",
    "environ_sizes_get",
    "environ_get",
    "clock_res_get",
    "clock_time_get",
    "random_get",
    "proc_exit",
    "proc_raise",
    "sched_yield",
];
pub(crate) const ENOTSUP: i32 = 58;
/// A module's linear memory may grow to this much unless its manifest or `--memory` says
/// otherwise (ADR-39).
pub(crate) const MEMORY_DEFAULT_MIB: u32 = sandbox::MEMORY_DEFAULT_MIB;
pub(crate) const USAGE: &str = "usage: run [--engine wasmi|aot] [--dir path[:as]]... [--env NAME[=value]]... [--net 'listen tcp|udp PORT' | 'connect tcp|udp HOST:PORT']... [--memory MiB] [--fuel millions] <module.wasm|module.aot> [args]";

pub(crate) struct Wasi {
    /// Fuel for each burst: refilled on every input or output (`refuel`).
    pub(crate) fuel: u64,
    pub(crate) args: Vec<String>,
    pub(crate) env: Vec<String>,
    pub(crate) limits: engine::StoreLimits,
    pub(crate) files: files::Files,
    /// The real-time clock in nanoseconds when `now` read `.1` (the RTC counts seconds; the
    /// counter gives the rest).
    pub(crate) wall_base: Option<(u64, u64)>,
    /// The module's memory, once it is instantiated (`engine::memory` may use it).
    pub(crate) memory: Option<engine::Memory>,
    /// bytes the engine reserves for the module's memory at start (what it asked for
    /// by name; 0: grown as needed), so it grows without copying up to what it was promised.
    pub(crate) reserve: usize,
}

/// The real-time clock, in nanoseconds since the Unix epoch (0 if there is no RTC).
pub(crate) fn realtime_ns(w: &mut Wasi) -> u64 {
    let now = libos::now().as_nanos() as u64;
    let (wall, at) = *w.wall_base.get_or_insert_with(|| {
        let wall = libos::wall_clock()
            .unwrap_or(0)
            .saturating_mul(1_000_000_000);
        (wall, now)
    });
    wall.saturating_add(now - at)
}

/// Clock `id` now, in nanoseconds: 0 is real time, the others the monotonic counter.
pub(crate) fn clock_ns(w: &mut Wasi, id: u32) -> u64 {
    match id {
        0 => realtime_ns(w),
        _ => libos::now().as_nanos() as u64,
    }
}

/// ADR-67: how `/bin/wasm`'s `run` begins an error when `wasmi` cannot take the
/// module at all (a proposal it does not have, or the module limits).
pub(crate) const CANNOT_TAKE: &str = "wasmi cannot take it: ";

/// Steps below the other programs (priority 60) a module runs, so that one that loops cannot
/// take the CPU from `sshd`, the shell or other programs.
pub(crate) const NICE: u8 = 10;

/// `run`'s command line, manifest and limits, then `run` on this program's engine (`this`):
/// the module's path, its state, and its memory limit in MiB. Another engine asked for (`--engine`,
/// the manifest's `engine`, an `.aot` path): `/bin/wasm` hands the whole command over to
/// `/bin/aot` (ADR-42).
pub(crate) fn main(
    args: libos::Args,
    this: sandbox::Engine,
    run: fn(&str, Wasi, u32) -> Result<i64, String>,
) -> i64 {
    // The interpreter and a module take more than 2 MiB: large pages save init's CSlots.
    libos::prefer_large_pages();
    let _ = libos::nice(NICE);
    let argv: Vec<&str> = args.iter().collect();
    // Options before the module: what it is given when it has no manifest.
    let (mut cli, mut i, mut given) = (sandbox::Grants::default(), 1, false);
    let mut asked: Option<sandbox::Engine> = None;
    while let Some(&opt) = argv.get(i).filter(|a| a.starts_with("--")) {
        let Some(&value) = argv.get(i + 1) else {
            eprintln!("{USAGE}");
            return 2;
        };
        match opt {
            // Not something the module is given: allowed beside a manifest.
            "--engine" => match sandbox::engine(value) {
                Ok(e) => {
                    asked = Some(e);
                    i += 2;
                    continue;
                }
                Err(e) => {
                    eprintln!("run: {e}");
                    return 2;
                }
            },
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
    // An engine asked for by name is kept, even for a module it cannot take.
    let explicit = asked.is_some() || grants.engine.is_some();
    let engine =
        asked
            .or(grants.engine)
            .unwrap_or(if path.ends_with(".aot") || is_component(path) {
                sandbox::Engine::Aot
            } else {
                sandbox::Engine::Wasmi
            });
    if engine != this {
        if this == sandbox::Engine::Aot {
            eprintln!("run: {path}: /bin/aot runs compiled modules only; `run` runs the others");
            return 2;
        }
        // The same command line: `/bin/aot` reads the manifest and options again. It replaces
        // this program (`exec`): same PID, so `kill`, `svcmgr` and the shell's wait see
        // the module, and this program's memory is freed.
        let e = libos::Command::new("/bin/aot").args(&argv[1..]).exec();
        eprintln!("run: /bin/aot: {e:?}");
        return 1;
    }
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
    let reserve = grants.memory_mib.map_or(0, |m| (m as usize) << 20);
    let files = files::Files::new(grants);
    let state = Wasi {
        fuel,
        // The module's own argv: its path first, as a command's name.
        args: argv[i..].iter().map(|&a| String::from(a)).collect(),
        env,
        limits: engine::StoreLimitsBuilder::new()
            .memory_size((mib as usize) << 20)
            .build(),
        files,
        wall_base: None,
        memory: None,
        reserve,
    };
    match run(path, state, mib) {
        Ok(code) => code,
        // ADR-67: what `wasmi` cannot take runs on `/bin/aot` when it
        // was compiled and signed for it (`app.aot` beside `app.wasm`), as if asked for.
        Err(e)
            if this == sandbox::Engine::Wasmi
                && !explicit
                && e.starts_with(CANNOT_TAKE)
                && path
                    .strip_suffix(".wasm")
                    .is_some_and(|s| libos::fs::metadata(&alloc::format!("{s}.aot")).is_ok()) =>
        {
            eprintln!(
                "run: {path}: {}; its compiled module runs on /bin/aot",
                &e[CANNOT_TAKE.len()..]
            );
            let mut args = alloc::vec!["--engine", "aot"];
            args.extend_from_slice(&argv[1..]);
            let e = libos::Command::new("/bin/aot").args(&args).exec();
            eprintln!("run: /bin/aot: {e:?}");
            1
        }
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

/// Whether the file at `path` is a WASI Preview 2 component (its layer field), which only
/// `/bin/aot` runs (ADR-43).
fn is_component(path: &str) -> bool {
    let mut head = [0u8; 8];
    libos::fs::File::open(path)
        .and_then(|mut f| f.read(&mut head))
        .is_ok_and(|n| n == 8 && head[..4] == *b"\0asm" && head[6..8] == [1, 0])
}

/// The manifest beside `path` (`app.toml` for `app.wasm` or `app.aot`), if there is one.
pub(crate) fn manifest_of(path: &str) -> Result<Option<sandbox::Grants>, String> {
    let stem = path
        .strip_suffix(".wasm")
        .or_else(|| path.strip_suffix(".aot"))
        .unwrap_or(path);
    let toml = alloc::format!("{stem}.toml");
    match libos::fs::read_to_string(&toml) {
        Ok(text) => sandbox::manifest(&text)
            .map(Some)
            .map_err(|e| alloc::format!("{toml}: {e}")),
        Err(libos::Error::NotFound) => Ok(None),
        Err(e) => Err(alloc::format!("{toml}: {e:?}")),
    }
}

/// A new burst: the module did input or output, so its CPU limit starts again. A module that
/// loops without any (or calling only clocks and the like) runs out.
pub(crate) fn refuel(c: &mut Caller<'_, Wasi>) {
    let fuel = c.data().fuel;
    let _ = c.set_fuel(fuel);
}

pub(crate) fn memory(caller: &Caller<'_, Wasi>) -> Option<engine::Memory> {
    engine::memory(caller)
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

pub(crate) fn define_wasi(l: &mut Linker<Wasi>) -> Result<(), engine::LinkError> {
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
    // Clock 0 is real time (the RTC, with the counter's nanoseconds), the others (monotonic,
    // process and thread CPU time) the monotonic counter.
    l.func_wrap(
        WASI,
        "clock_time_get",
        |mut c: Caller<'_, Wasi>, id: u32, _precision: u64, out: u32| -> i32 {
            if id > 3 {
                return EINVAL;
            }
            let ns = clock_ns(c.data_mut(), id);
            let Some(m) = memory(&c) else { return EFAULT };
            match m.write(&mut c, out as usize, &ns.to_le_bytes()) {
                Ok(()) => SUCCESS,
                Err(_) => EFAULT,
            }
        },
    )?;
    l.func_wrap(
        WASI,
        "clock_res_get",
        |mut c: Caller<'_, Wasi>, id: u32, out: u32| -> i32 {
            if id > 3 {
                return EINVAL;
            }
            let ns = libos::clock_resolution().as_nanos() as u64;
            let Some(m) = memory(&c) else { return EFAULT };
            match m.write(&mut c, out as usize, &ns.to_le_bytes()) {
                Ok(()) => SUCCESS,
                Err(_) => EFAULT,
            }
        },
    )?;
    l.func_wrap(WASI, "sched_yield", |mut c: Caller<'_, Wasi>| -> i32 {
        refuel(&mut c);
        libos::yield_now();
        SUCCESS
    })?;
    // Signals are not WASI's any more (and seOS has none): raising one is refused.
    l.func_wrap(
        WASI,
        "proc_raise",
        |_: Caller<'_, Wasi>, _sig: u32| -> i32 { ENOTSUP },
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
        |_: Caller<'_, Wasi>, code: i32| -> Result<(), engine::Error> { Err(engine::exit(code)) },
    )?;
    Ok(())
}
