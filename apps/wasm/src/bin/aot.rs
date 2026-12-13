//! `/bin/aot` (ADR-42): runs a WebAssembly module compiled ahead of time on the host
//! and signed (`cargo xtask aot`), with Wasmtime. `run --engine aot app.wasm`, `engine = "aot"`
//! in `app.toml` and `run app.aot` come here (through `/bin/wasm`); `aot ...` works as well.
//!
//! - The module's `.aot` file (`app.aot` beside `app.wasm`) goes into this program's code
//!   region; `init` checks its signature and maps it read-only and executable (`CODE_SEAL`), and
//!   Wasmtime uses it there. Unsigned, changed or foreign files are refused, never run on
//!   `wasmi` instead. When a `.wasm` is named, the `.aot` must have been compiled from it.
//! - WASI, rights and limits are `/bin/wasm`'s own code (`wasi.rs`, `files.rs`); `engine` below
//!   names Wasmtime's types for it.
//! - The module runs on a 2 MiB stack in this program's scratch memory, with nothing mapped
//!   below it: wasm frames are on the native stack, and a program's own stack is 64 KiB.
#![no_std]
#![no_main]

extern crate alloc;

#[path = "../files.rs"]
mod files;
#[path = "../netfilter.rs"]
mod netfilter;
#[path = "../p2.rs"]
mod p2;
#[path = "../p2_fs.rs"]
mod p2_fs;
#[path = "../p2_http.rs"]
mod p2_http;
#[path = "../p2_net.rs"]
mod p2_net;
#[path = "../spec.rs"]
mod spec;
#[path = "../spec_aot.rs"]
mod spec_aot;
#[path = "../wasi.rs"]
mod wasi;

use alloc::string::String;
use alloc::sync::Arc;
use core::ptr::NonNull;

use wasmtime::component::Component;
use wasmtime::{
    Config, CustomCodeMemory, Engine, ExternType, Linker, Module, Precompiled, Store, Val, ValType,
};

use wasi::{ENOSYS, OFFERED, WASI, Wasi, define_wasi};

use libos::eprintln;

libos::entry!(main);

/// Wasmtime's types, as `wasi.rs` and `files.rs` use them.
mod engine {
    pub use wasmtime::{Caller, Instance, Linker, Memory, Store, StoreLimits, StoreLimitsBuilder};
    pub type LinkError = wasmtime::Error;
    pub type Error = wasmtime::Error;

    /// `proc_exit`'s code, carried out of the module as an error.
    #[derive(Debug)]
    pub struct Exit(pub i32);

    impl core::fmt::Display for Exit {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            write!(f, "exit {}", self.0)
        }
    }

    impl core::error::Error for Exit {}

    pub fn exit(code: i32) -> Error {
        wasmtime::Error::new(Exit(code))
    }

    /// The memory `run` kept (Wasmtime's `Caller::get_export` needs `&mut`).
    pub fn memory(caller: &Caller<'_, crate::Wasi>) -> Option<Memory> {
        caller.data().memory
    }
}

fn main(args: libos::Args) -> i64 {
    let argv: alloc::vec::Vec<&str> = args.iter().collect();
    if argv.get(1) == Some(&"--netfilter") {
        return run_netfilter(&argv[2..]);
    }
    // a WebAssembly specification test file (`spec.rs`).
    if let (Some(&"--spec"), Some(dir)) = (argv.get(1), argv.get(2)) {
        libos::prefer_large_pages();
        let _ = libos::nice(wasi::NICE);
        return match spec_aot::Aot::new(dir) {
            Ok(mut e) => spec::run(dir, &mut e),
            Err(e) => {
                eprintln!("aot --spec: {e}");
                2
            }
        };
    }
    wasi::main(args, sandbox::Engine::Aot, run)
}

/// ADR-44: `aot --netfilter ...`: a packet-filter plugin compiled and signed
/// (`plugin.aot` beside `plugin.wasm`), on Wasmtime.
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
        let code = load(&o.path)?;
        let engine = Engine::new(&config()).map_err(|e| alloc::format!("{e}"))?;
        // SAFETY: as in `run`: sealed after its signature was checked.
        let module = unsafe { Module::deserialize_raw(&engine, NonNull::from(code)) }
            .map_err(|e| alloc::format!("{}: {e}", aot_path(&o.path)))?;
        let mut store = Store::new(&engine, netfilter::state(&o.path));
        store.limiter(|s| &mut s.limits);
        store
            .set_fuel(u64::MAX)
            .map_err(|e| alloc::format!("{e}"))?;
        let mut linker = Linker::<Wasi>::new(&engine);
        netfilter::define(&mut linker).map_err(|e| alloc::format!("{e}"))?;
        let mut stack = libos::Scratch::new(STACK).map_err(|e| alloc::format!("stack: {e:?}"))?;
        let mut made = None;
        on_stack(stack.bytes(), || {
            made = Some(linker.instantiate(&mut store, &module))
        });
        let instance = made.unwrap().map_err(|e| alloc::format!("{e}"))?;
        store.data_mut().memory = instance.get_memory(&mut store, "memory");
        netfilter::serve(&mut store, &instance, &o, &mut |f| {
            on_stack(stack.bytes(), f)
        })
    })();
    netfilter::exit(&o.path, r)
}

/// Wasmtime's settings: those `xtask` compiled with (xtask/src/aotc.rs, `config`), or it
/// refuses the module.
fn config() -> Config {
    let mut c = Config::new();
    c.signals_based_traps(false)
        .memory_reservation(0)
        .memory_guard_size(0)
        .memory_init_cow(false)
        .consume_fuel(true)
        .wasm_gc(true)
        .wasm_function_references(true)
        .wasm_exceptions(true)
        .wasm_custom_page_sizes(true)
        .with_custom_code_memory(Some(Arc::new(Sealed)));
    c
}

/// The code is executable already: `init` sealed it.
struct Sealed;

impl CustomCodeMemory for Sealed {
    fn required_alignment(&self) -> usize {
        abi::PAGE
    }
    fn publish_executable(&self, _ptr: *const u8, _len: usize) -> wasmtime::Result<()> {
        Ok(())
    }
    fn unpublish_executable(&self, _ptr: *const u8, _len: usize) -> wasmtime::Result<()> {
        Ok(())
    }
}

/// Wasmtime's per-thread state (wasmtime-platform.h): this program has one thread.
static mut TLS: [*mut u8; 2] = [core::ptr::null_mut(); 2];

#[unsafe(no_mangle)]
extern "C" fn wasmtime_tls_get(slot: usize) -> *mut u8 {
    // SAFETY: one thread; Wasmtime passes slot 0 or 1.
    unsafe { TLS[slot] }
}

#[unsafe(no_mangle)]
extern "C" fn wasmtime_tls_set(slot: usize, ptr: *mut u8) {
    // SAFETY: as above.
    unsafe { TLS[slot] = ptr }
}

/// The `.aot` file for `path`: itself, or `app.aot` beside `app.wasm`.
fn aot_path(path: &str) -> String {
    match path.strip_suffix(".wasm") {
        Some(stem) => alloc::format!("{stem}.aot"),
        None => String::from(path),
    }
}

/// Seals the module's `.aot` file in the code region; the compiled module there. The file is
/// read straight into the region: a large one (ripgrep's is 17 MB) is in memory once.
fn load(path: &str) -> Result<&'static [u8], String> {
    let aot = aot_path(path);
    let fail = |e: libos::Error| match e {
        libos::Error::NotFound => {
            alloc::format!("{aot}: not found (compile it with `cargo xtask aot`, ADR-42)")
        }
        e => alloc::format!("{aot}: {e:?}"),
    };
    let mut file = libos::fs::File::open(&aot).map_err(fail)?;
    let len = file.metadata().map_err(fail)?.size as usize;
    if !(aotfile::HEADER..=abi::CODE_MAX).contains(&len) {
        return Err(alloc::format!("{aot}: not a compiled module"));
    }
    let region = libos::code_region(len).map_err(|e| alloc::format!("{aot}: {e:?}"))?;
    let mut at = 0;
    while at < len {
        match file.read(&mut region[at..]).map_err(fail)? {
            0 => return Err(alloc::format!("{aot}: shorter than it says")),
            n => at += n,
        }
    }
    drop(file);
    if path != aot {
        let wasm = libos::fs::read(path).map_err(|e| alloc::format!("{path}: {e:?}"))?;
        if region[104..136] != aotfile::wasm_sha256(&wasm) {
            return Err(alloc::format!("{aot}: not compiled from {path}"));
        }
    }
    let len = libos::seal_code().map_err(|e| match e {
        libos::Error::NotPermitted => {
            alloc::format!("{aot}: not signed by a key in /etc/aot-keys; refused")
        }
        libos::Error::BadRequest => alloc::format!("{aot}: not a valid compiled module; refused"),
        e => alloc::format!("{aot}: {e:?}"),
    })?;
    // SAFETY: sealed: read-only and executable until this program ends (it asks for no other
    // code region).
    Ok(unsafe { core::slice::from_raw_parts((abi::CODE + aotfile::HEADER) as *const u8, len) })
}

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
    // 16-aligned, and the stack outlives the call.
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

/// The module's stack.
const STACK: usize = 2 << 20;

/// Loads, links and starts the module; its exit code, or what went wrong (`trap: ...`, or
/// "fuel" for the CPU limit, as `/bin/wasm`).
fn run(path: &str, state: Wasi, _mib: u32) -> Result<i64, String> {
    let code = load(path)?;
    let mut config = config();
    // each memory takes what the module asked for at once, so it grows without a
    // copy (Wasmtime checks no compiled code against this setting).
    config.memory_reservation_for_growth(state.reserve as u64);
    let engine = Engine::new(&config).map_err(|e| alloc::format!("{e}"))?;
    if Engine::detect_precompiled(code) == Some(Precompiled::Component) {
        return run_component(path, &engine, code, state);
    }
    // SAFETY: `init` sealed these bytes after checking a trusted signature over them; they stay
    // read-only and mapped while this program runs.
    let module = unsafe { Module::deserialize_raw(&engine, NonNull::from(code)) }
        .map_err(|e| alloc::format!("{}: {e}", aot_path(path)))?;
    let fuel = state.fuel;
    let mut store = Store::new(&engine, state);
    store.limiter(|s| &mut s.limits);
    store.set_fuel(fuel).map_err(|e| alloc::format!("{e}"))?;
    let mut linker = Linker::<Wasi>::new(&engine);
    define_wasi(&mut linker).map_err(|e| alloc::format!("{e}"))?;
    files::define(&mut linker).map_err(|e| alloc::format!("{e}"))?;
    // WASI calls not offered: ENOSYS (or a trap for other shapes), as in /bin/wasm.
    for import in module.imports() {
        if let ExternType::Func(ty) = import.ty()
            && import.module() == WASI
            && !OFFERED.contains(&import.name())
            && !files::NAMES.contains(&import.name())
        {
            let mut results = ty.results();
            let returns_errno = results.len() == 1 && matches!(results.next(), Some(ValType::I32));
            let name = String::from(import.name());
            linker
                .func_new(WASI, import.name(), ty.clone(), move |_, _, results| {
                    if returns_errno {
                        results[0] = Val::I32(ENOSYS);
                        Ok(())
                    } else {
                        Err(wasmtime::format_err!("{name} is not supported"))
                    }
                })
                .map_err(|e| alloc::format!("{e}"))?;
        }
    }
    let mut stack = libos::Scratch::new(STACK).map_err(|e| alloc::format!("stack: {e:?}"))?;
    let mut ended = None;
    on_stack(stack.bytes(), || {
        ended = Some((|| {
            let instance = linker.instantiate(&mut store, &module)?;
            store.data_mut().memory = instance.get_memory(&mut store, "memory");
            let start = instance.get_typed_func::<(), ()>(&mut store, "_start")?;
            start.call(&mut store, ())
        })());
    });
    exit_code(ended.unwrap().map(|()| 0))
}

/// The exit code of a module or component that ended, or what went wrong (`trap: ...`, or
/// "fuel" for the CPU limit, as `/bin/wasm`).
fn exit_code(ended: wasmtime::Result<i64>) -> Result<i64, String> {
    match ended {
        Ok(code) => Ok(code),
        Err(e) => match e.downcast_ref::<engine::Exit>() {
            Some(engine::Exit(code)) => Ok(*code as i64),
            None => match e.downcast_ref::<wasmtime::Trap>() {
                Some(wasmtime::Trap::OutOfFuel) => Err(String::from("out of fuel")),
                Some(t) => Err(alloc::format!("trap: {t}")),
                None => Err(alloc::format!("{e}")),
            },
        },
    }
}

/// ADR-43: a WASI Preview 2 component. A command (`wasi:cli/run`) runs once; an
/// HTTP handler (`wasi:http/incoming-handler`) is served (`serve`).
fn run_component(
    path: &str,
    engine: &Engine,
    code: &'static [u8],
    state: Wasi,
) -> Result<i64, String> {
    let err = |e: wasmtime::Error| alloc::format!("{e}");
    // SAFETY: as for a module (`run`).
    let component = unsafe { Component::deserialize_raw(engine, NonNull::from(code)) }
        .map_err(|e| alloc::format!("{}: {e}", aot_path(path)))?;
    let mut linker = wasmtime::component::Linker::<p2::State>::new(engine);
    p2::define(&mut linker, state.fuel).map_err(err)?;
    let pre = linker.instantiate_pre(&component).map_err(err)?;
    // What it exports, by name: any 0.2 version.
    let exported = |prefix: &str| {
        component
            .component_type()
            .exports(engine)
            .map(|(name, _)| name)
            .find(|name| name.starts_with(prefix))
            .map(String::from)
    };
    let mut stack = libos::Scratch::new(STACK).map_err(|e| alloc::format!("stack: {e:?}"))?;
    let state = p2::State::new(state);
    if let Some(name) = exported("wasi:cli/run@0.2") {
        let mut store = component_store(engine, state)?;
        let mut ended = None;
        on_stack(stack.bytes(), || {
            ended = Some((|| {
                let instance = pre.instantiate(&mut store)?;
                let run = export_func(&instance, &mut store, &name, "run")?;
                let run = run.typed::<(), (Result<(), ()>,)>(&store)?;
                Ok(run.call(&mut store, ())?.0)
            })());
        });
        return exit_code(ended.unwrap().map(|r| if r.is_ok() { 0 } else { 1 }));
    }
    if let Some(name) = exported("wasi:http/incoming-handler@0.2") {
        return serve(path, engine, &pre, &name, state, &mut stack);
    }
    Err(String::from(
        "a component must export wasi:cli/run or wasi:http/incoming-handler (WASI 0.2)",
    ))
}

/// A store for a component, with its memory and CPU limits.
fn component_store(engine: &Engine, state: p2::State) -> Result<Store<p2::State>, String> {
    let fuel = state.wasi.fuel;
    let mut store = Store::new(engine, state);
    store.limiter(|s| &mut s.wasi.limits);
    store.set_fuel(fuel).map_err(|e| alloc::format!("{e}"))?;
    Ok(store)
}

/// Function `func` of exported instance `instance` (`wasi:cli/run@0.2.0`...).
fn export_func(
    i: &wasmtime::component::Instance,
    store: &mut Store<p2::State>,
    instance: &str,
    func: &str,
) -> wasmtime::Result<wasmtime::component::Func> {
    let at = i
        .get_export_index(&mut *store, None, instance)
        .ok_or_else(|| wasmtime::format_err!("no export {instance}"))?;
    let f = i
        .get_export_index(&mut *store, Some(&at), func)
        .ok_or_else(|| wasmtime::format_err!("no function {func} in {instance}"))?;
    i.get_func(&mut *store, f)
        .ok_or_else(|| wasmtime::format_err!("{instance}: {func} is not a function"))
}

/// Serves an HTTP handler on the port of its `listen tcp PORT` rule, until it is stopped: each
/// request in a new store (its own fuel and memory), as `wasmtime serve` does. A request that
/// traps is answered 500, and the next one is served.
fn serve(
    path: &str,
    engine: &Engine,
    pre: &wasmtime::component::InstancePre<p2::State>,
    name: &str,
    first: p2::State,
    stack: &mut libos::Scratch,
) -> Result<i64, String> {
    use wasmtime::component::Resource;
    let port = p2_http::serve_port(&first.wasi.files.grants)?;
    let listener =
        libos::net::TcpListener::bind(port).map_err(|e| alloc::format!("port {port}: {e:?}"))?;
    libos::println!("{path}: serving wasi:http on port {port}");
    loop {
        let Ok((conn, _)) = listener.accept() else {
            continue;
        };
        let mut state = first.again();
        let (req, mut conn) = p2_http::read_request(&mut state, conn);
        let req = match req {
            Ok(r) => r,
            Err(Some(status)) => {
                p2_http::respond(&mut state, &mut conn, status, false);
                continue;
            }
            Err(None) => continue,
        };
        let head = p2_http::is_head(&state, &req);
        let out = p2_http::new_outparam(&mut state).map_err(|e| alloc::format!("{e}"))?;
        let mut store = component_store(engine, state)?;
        let mut args = Some((req, out));
        let mut ended = None;
        on_stack(stack.bytes(), || {
            ended = Some((|| {
                let instance = pre.instantiate(&mut store)?;
                let handle = export_func(&instance, &mut store, name, "handle")?;
                let handle = handle
                    .typed::<(Resource<p2_http::InRequest>, Resource<p2_http::ResponseOut>), ()>(
                        &store,
                    )?;
                handle.call(&mut store, args.take().unwrap())
            })());
        });
        if let Some(Err(e)) = ended {
            eprintln!(
                "{path}: a request failed: {}",
                exit_code(Err(e)).unwrap_err()
            );
        }
        p2_http::respond(store.data_mut(), &mut conn, 500, head);
    }
}
