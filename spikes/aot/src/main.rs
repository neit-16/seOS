//! earlier spike: Wasmtime without std, running modules precompiled on the host
//! (`spikes/aotc`). `aot [--fuel N] [--memory MiB] <module> [args...]` runs one of the modules
//! linked in (build.rs); `--fuel` picks the build with fuel counting and stops it after N
//! units (exit 152, as /bin/wasm's CPU limit); a trap ends it with 134.
//!
//! seOS keeps W^X and gives programs no call to make memory executable, so the compiled code is
//! linked into this program's own text segment (mapped read and execute by `init`, as any
//! program's code) and used in place (`Module::deserialize_raw`). The WASI calls `cpu.wasm`
//! needs are implemented here; any other import traps.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ptr::NonNull;

use libos::eprintln;
use wasmtime::{Caller, Config, CustomCodeMemory, Engine, Linker, Module, Store};

libos::entry!(main);

#[repr(C, align(65536))]
struct Code<T: ?Sized>(T);

include!(concat!(env!("OUT_DIR"), "/modules.rs"));

/// The code is already executable: it is in the text segment.
struct InText;

impl CustomCodeMemory for InText {
    fn required_alignment(&self) -> usize {
        4096
    }
    fn publish_executable(&self, _ptr: *const u8, _len: usize) -> wasmtime::Result<()> {
        Ok(())
    }
    fn unpublish_executable(&self, _ptr: *const u8, _len: usize) -> wasmtime::Result<()> {
        Ok(())
    }
}

/// Wasmtime's per-thread state: this program has one thread.
static mut TLS: [*mut u8; 2] = [core::ptr::null_mut(); 2];

#[unsafe(no_mangle)]
extern "C" fn wasmtime_tls_get(slot: usize) -> *mut u8 {
    // SAFETY: one thread; `slot` is 0 or 1 (wasmtime-platform.h).
    unsafe { TLS[slot] }
}

#[unsafe(no_mangle)]
extern "C" fn wasmtime_tls_set(slot: usize, ptr: *mut u8) {
    // SAFETY: as above.
    unsafe { TLS[slot] = ptr }
}

struct Wasi {
    args: Vec<&'static str>,
    exit: Option<i32>,
    limits: wasmtime::StoreLimits,
    env: &'static [u8],
}

const EBADF: i32 = 8;

fn memory<'a>(caller: &'a mut Caller<'_, Wasi>) -> &'a mut [u8] {
    match caller.get_export("memory") {
        Some(wasmtime::Extern::Memory(m)) => m.data_mut(caller),
        _ => &mut [],
    }
}

fn put(mem: &mut [u8], at: u32, bytes: &[u8]) -> i32 {
    match mem.get_mut(at as usize..at as usize + bytes.len()) {
        Some(d) => {
            d.copy_from_slice(bytes);
            0
        }
        None => 21, // EFAULT
    }
}

fn u32_at(mem: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(mem.get(at..at + 4)?.try_into().ok()?))
}

fn wasi(linker: &mut Linker<Wasi>) -> wasmtime::Result<()> {
    let m = "wasi_snapshot_preview1";
    linker.func_wrap(
        m,
        "fd_write",
        |mut c: Caller<'_, Wasi>, fd: i32, iovs: u32, n: u32, out: u32| {
            let mem = memory(&mut c);
            let mut total = 0u32;
            for i in 0..n as usize {
                let at = iovs as usize + 8 * i;
                let (Some(p), Some(l)) = (u32_at(mem, at), u32_at(mem, at + 4)) else {
                    return 21;
                };
                let Some(data) = mem.get(p as usize..p as usize + l as usize) else {
                    return 21;
                };
                let _ = libos::stdio::write_fd(fd as usize, data);
                total += l;
            }
            put(mem, out, &total.to_le_bytes())
        },
    )?;
    linker.func_wrap(
        m,
        "clock_time_get",
        |mut c: Caller<'_, Wasi>, _id: i32, _p: i64, out: u32| {
            let ns = libos::now().as_nanos() as u64;
            put(memory(&mut c), out, &ns.to_le_bytes())
        },
    )?;
    linker.func_wrap(
        m,
        "args_sizes_get",
        |mut c: Caller<'_, Wasi>, argc: u32, size: u32| {
            let n = c.data().args.len() as u32;
            let bytes: usize = c.data().args.iter().map(|a| a.len() + 1).sum();
            let mem = memory(&mut c);
            put(mem, argc, &n.to_le_bytes()) | put(mem, size, &(bytes as u32).to_le_bytes())
        },
    )?;
    linker.func_wrap(
        m,
        "args_get",
        |mut c: Caller<'_, Wasi>, argv: u32, buf: u32| {
            let args = c.data().args.clone();
            let mem = memory(&mut c);
            let mut at = buf;
            for (i, a) in args.iter().enumerate() {
                if put(mem, argv + 4 * i as u32, &at.to_le_bytes()) != 0
                    || put(mem, at, a.as_bytes()) != 0
                    || put(mem, at + a.len() as u32, &[0]) != 0
                {
                    return 21;
                }
                at += a.len() as u32 + 1;
            }
            0
        },
    )?;
    // One variable: the engine's name in cpu.wasm's lines.
    linker.func_wrap(
        m,
        "environ_sizes_get",
        |mut c: Caller<'_, Wasi>, n: u32, size: u32| {
            let len = c.data().env.len() as u32;
            let mem = memory(&mut c);
            put(mem, n, &1u32.to_le_bytes()) | put(mem, size, &len.to_le_bytes())
        },
    )?;
    linker.func_wrap(
        m,
        "environ_get",
        |mut c: Caller<'_, Wasi>, envp: u32, buf: u32| {
            let env = c.data().env;
            let mem = memory(&mut c);
            put(mem, envp, &buf.to_le_bytes()) | put(mem, buf, env)
        },
    )?;
    linker.func_wrap(m, "fd_prestat_get", |_: i32, _: u32| EBADF)?;
    linker.func_wrap(m, "fd_prestat_dir_name", |_: i32, _: u32, _: u32| EBADF)?;
    linker.func_wrap(
        m,
        "fd_fdstat_get",
        |mut c: Caller<'_, Wasi>, fd: i32, out: u32| {
            if !(0..3).contains(&fd) {
                return EBADF;
            }
            let mut stat = [0u8; 24];
            stat[0] = 2; // character device
            put(memory(&mut c), out, &stat)
        },
    )?;
    linker.func_wrap(
        m,
        "random_get",
        |mut c: Caller<'_, Wasi>, buf: u32, len: u32| {
            let mem = memory(&mut c);
            match mem.get_mut(buf as usize..buf as usize + len as usize) {
                Some(d) => libos::random(d).map_or(29, |()| 0), // EIO
                None => 21,
            }
        },
    )?;
    linker.func_wrap(
        m,
        "proc_exit",
        |mut c: Caller<'_, Wasi>, code: i32| -> wasmtime::Result<()> {
            c.data_mut().exit = Some(code);
            Err(wasmtime::format_err!("exit {code}"))
        },
    )?;
    Ok(())
}

/// Wasm frames run on the native stack, and a seOS program's is 64 KiB: the module runs on
/// this one, taken from the heap.
const STACK: usize = 2 << 20;

/// Runs `f` with the stack pointer at the top of `stack`.
fn on_stack(stack: &mut [u8], mut f: impl FnMut()) {
    extern "C" fn tramp(data: *mut u8) {
        // SAFETY: `data` is the `&mut dyn FnMut()` passed below, alive for the call.
        let f = unsafe { &mut *(data as *mut &mut dyn FnMut()) };
        f();
    }
    let mut dynf: &mut dyn FnMut() = &mut f;
    let top = (stack.as_mut_ptr() as usize + stack.len()) & !15;
    // SAFETY: x20 (callee-saved) keeps the old stack pointer across the call; `top` is
    // 16-aligned and the stack outlives the call.
    unsafe {
        core::arch::asm!(
            "mov x20, sp",
            "mov sp, {top}",
            "blr {tramp}",
            "mov sp, x20",
            top = in(reg) top,
            tramp = in(reg) tramp as *const () as usize,
            in("x0") &mut dynf as *mut &mut dyn FnMut() as *mut u8,
            out("x20") _,
            clobber_abi("C"),
        );
    }
}

struct Options {
    fuel: Option<u64>,
    memory_mib: usize,
    module: &'static str,
    args: Vec<&'static str>,
}

fn run(o: &Options) -> wasmtime::Result<i32> {
    let t0 = libos::now();
    let name = alloc::format!(
        "{}{}",
        o.module,
        if o.fuel.is_some() { "-fuel" } else { "" }
    );
    // black_box: built without modules (to measure the runtime alone), LTO would drop it all.
    let Some(&(_, code)) = core::hint::black_box(MODULES)
        .iter()
        .find(|(n, _)| *n == name)
    else {
        wasmtime::bail!("no module {name} linked in");
    };
    let mut c = Config::new();
    c.signals_based_traps(false)
        .memory_reservation(0)
        .memory_guard_size(0)
        .memory_reservation_for_growth(0)
        .consume_fuel(o.fuel.is_some())
        .with_custom_code_memory(Some(Arc::new(InText)));
    let engine = Engine::new(&c)?;
    // SAFETY: the bytes are aotc's output for this Wasmtime version, linked into this program
    // and never written (read-only text).
    let module = unsafe { Module::deserialize_raw(&engine, NonNull::from(code))? };
    let mut linker = Linker::new(&engine);
    wasi(&mut linker)?;
    linker.define_unknown_imports_as_traps(&module)?;
    let limits = wasmtime::StoreLimitsBuilder::new()
        .memory_size(o.memory_mib << 20)
        .build();
    let env: &[u8] = if o.fuel.is_some() {
        b"CPU_ENGINE=aot-fuel\0"
    } else {
        b"CPU_ENGINE=aot\0"
    };
    let state = Wasi {
        args: o.args.clone(),
        exit: None,
        limits,
        env,
    };
    let mut store = Store::new(&engine, state);
    store.limiter(|s| &mut s.limits);
    if let Some(fuel) = o.fuel {
        store.set_fuel(fuel)?;
    }
    let instance = linker.instantiate(&mut store, &module)?;
    let start = instance.get_typed_func::<(), ()>(&mut store, "_start")?;
    eprintln!(
        "aot: {name} ready in {} us",
        (libos::now() - t0).as_micros()
    );
    let mut stack = alloc::vec![0u8; STACK];
    let mut r = None;
    on_stack(&mut stack, || r = Some(start.call(&mut store, ())));
    if let Some(fuel) = o.fuel {
        eprintln!("aot: fuel used {}", fuel - store.get_fuel()?);
    }
    match (r.unwrap(), store.data().exit) {
        (_, Some(code)) => Ok(code),
        (Ok(()), None) => Ok(0),
        (Err(e), None) => match e.downcast_ref::<wasmtime::Trap>() {
            Some(wasmtime::Trap::OutOfFuel) => {
                eprintln!("aot: CPU limit reached");
                Ok(152)
            }
            Some(t) => {
                eprintln!("aot: trap: {t}");
                Ok(134)
            }
            None => Err(e),
        },
    }
}

fn main(args: libos::Args) -> i64 {
    let mut o = Options {
        fuel: None,
        memory_mib: 16,
        module: "",
        args: Vec::new(),
    };
    let mut it = args.iter().skip(1);
    while let Some(a) = it.next() {
        match a {
            "--fuel" => o.fuel = it.next().and_then(|n| n.parse().ok()),
            "--memory" => o.memory_mib = it.next().and_then(|n| n.parse().ok()).unwrap_or(16),
            m => {
                o.module = m;
                break;
            }
        }
    }
    o.args = core::iter::once(o.module).chain(it).collect();
    if o.module.is_empty() {
        eprintln!("usage: aot [--fuel N] [--memory MiB] <module> [args...]");
        return 2;
    }
    let code = run(&o).unwrap_or_else(|e| {
        eprintln!("aot: {e:?}");
        1
    });
    eprintln!("aot: done {code}");
    code as i64
}
