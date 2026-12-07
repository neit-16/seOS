//! ADR-44: a packet-filter plugin's host, `wasm --netfilter [--fail closed]
//! plugin.wasm [config]` (`/bin/aot` the same, for a plugin compiled and signed). `fw plugin
//! load` starts it. It attaches to `net` (`abi::net::FILTER_WAIT`), then hands each batch of
//! frames to the plugin and its verdicts back, until `fw plugin unload` or the plugin fails.
//!
//! A plugin is a core WebAssembly module, without WASI:
//! - exports `memory`, `buffer() -> i32` (the address of at least `BUFFER_MIN` bytes it gives
//!   the host) and `filter(count: i32, now_us: i64)`: the batch is at `buffer`, as `net` made it
//!   (`abi::net::filter`: a `Header`, then `count` `Record`s); it writes each record's `verdict`;
//! - may export `init(len: i32) -> i32`: the config file's `len` bytes are at `buffer`; 0 accepts;
//! - may import `seos.log(ptr: i32, len: i32)`: a line to its log (this program's stderr).
//!
//! Each batch gets `FUEL`: a plugin that loops runs out, traps, and this program ends (134);
//! `net` then gives what it held its default and logs it.

use alloc::string::String;
use alloc::vec::Vec;

use abi::net::filter::{Header, Record};
use libos::eprintln;

use crate::engine::{self, Caller, Instance, Linker, Store};
use crate::wasi::Wasi;

/// The room a plugin's `buffer` must have: a batch (8 KiB) or a config file.
pub const BUFFER_MIN: usize = 64 << 10;
/// Instructions a plugin may run on one batch: about 0.3 s of computing.
const FUEL: u64 = 1_000_000_000;
/// A plugin's memory may grow to this.
const MEMORY_MIB: u32 = 16;
pub const USAGE: &str = "usage: wasm --netfilter [--fail closed] plugin.wasm [config]";

pub struct Options {
    pub path: String,
    pub config: Option<String>,
    pub fail_closed: bool,
}

/// The command line after `--netfilter`.
pub fn options(argv: &[&str]) -> Result<Options, String> {
    let (fail_closed, rest) = match argv {
        ["--fail", "closed", rest @ ..] => (true, rest),
        ["--fail", "open", rest @ ..] => (false, rest),
        rest => (false, rest),
    };
    match rest {
        [path] => Ok(Options {
            path: String::from(*path),
            config: None,
            fail_closed,
        }),
        [path, config] => Ok(Options {
            path: String::from(*path),
            config: Some(String::from(*config)),
            fail_closed,
        }),
        _ => Err(String::from(USAGE)),
    }
}

/// A plugin's state: no arguments, files or network; its memory limit; fuel per batch.
pub fn state(path: &str) -> Wasi {
    Wasi {
        fuel: FUEL,
        args: alloc::vec![String::from(path)],
        env: Vec::new(),
        limits: engine::StoreLimitsBuilder::new()
            .memory_size((MEMORY_MIB as usize) << 20)
            .build(),
        files: crate::files::Files::new(sandbox::Grants::default()),
        wall_base: None,
        memory: None,
        reserve: 0,
    }
}

/// What a plugin may import: `seos.log`.
pub fn define(l: &mut Linker<Wasi>) -> Result<(), engine::LinkError> {
    l.func_wrap("seos", "log", |c: Caller<'_, Wasi>, at: u32, len: u32| {
        if let Some(m) = crate::wasi::memory(&c) {
            let mut line = alloc::vec![0u8; len.min(1024) as usize];
            if m.read(&c, at as usize, &mut line).is_ok() {
                eprintln!("{}", String::from_utf8_lossy(&line));
            }
        }
    })?;
    Ok(())
}

/// Runs the plugin `instance` until it is detached (0) or fails (`Err`: what went wrong, as
/// for a module: `trap: ...`, or "fuel"). `call` runs each call into the plugin (on `/bin/aot`,
/// on its large stack).
pub fn serve(
    store: &mut Store<Wasi>,
    instance: &Instance,
    o: &Options,
    call: &mut dyn FnMut(&mut dyn FnMut()),
) -> Result<i64, String> {
    let err = |e: engine::Error| alloc::format!("{e}");
    // A call into the plugin that fails is a trap (or "fuel"), whatever the engine says.
    let trap = |e: engine::Error| alloc::format!("trap: {e}");
    let memory = instance
        .get_memory(&mut *store, "memory")
        .ok_or_else(|| String::from("the plugin exports no memory"))?;
    store.data_mut().memory = Some(memory);
    store.set_fuel(FUEL).map_err(err)?;
    let filter = instance
        .get_typed_func::<(i32, i64), ()>(&mut *store, "filter")
        .map_err(|e| alloc::format!("the plugin exports no filter(i32, i64): {e}"))?;
    let buffer = instance
        .get_typed_func::<(), i32>(&mut *store, "buffer")
        .map_err(|e| alloc::format!("the plugin exports no buffer() -> i32: {e}"))?;
    let mut ended: Option<Result<i32, engine::Error>> = None;
    call(&mut || ended = Some(buffer.call(&mut *store, ())));
    let at = ended.take().unwrap().map_err(trap)? as u32 as usize;
    if at
        .checked_add(BUFFER_MIN)
        .is_none_or(|end| end > memory.data_size(&*store))
    {
        return Err(alloc::format!(
            "buffer() must give {BUFFER_MIN} bytes inside the plugin's memory"
        ));
    }
    if let Some(config) = &o.config {
        let text = libos::fs::read(config).map_err(|e| alloc::format!("{config}: {e:?}"))?;
        if text.len() > BUFFER_MIN {
            return Err(alloc::format!("{config}: larger than {BUFFER_MIN} bytes"));
        }
        let init = instance
            .get_typed_func::<i32, i32>(&mut *store, "init")
            .map_err(|e| alloc::format!("a config needs init(i32) -> i32: {e}"))?;
        memory
            .write(&mut *store, at, &text)
            .map_err(|e| alloc::format!("{e}"))?;
        store.set_fuel(FUEL).map_err(err)?;
        call(&mut || ended = Some(init.call(&mut *store, text.len() as i32)));
        match ended.take().unwrap().map_err(trap)? {
            0 => {}
            code => return Err(alloc::format!("{config}: init refused it ({code})")),
        }
    }
    let pid = libos::getpid();
    let (mut seq, mut judged) = (0u32, 0usize);
    let hsize = core::mem::size_of::<Header>();
    let rsize = core::mem::size_of::<Record>();
    loop {
        let n = match libos::net::filter_wait(seq, judged, o.fail_closed, pid) {
            Ok(n) => n,
            Err(libos::Error::Closed) => return Ok(0),
            Err(e) => return Err(alloc::format!("net: {e:?}")),
        };
        let page = libos::net::filter_page();
        // SAFETY: `net` wrote a Header at the page's start (plain repr(C) data).
        let header = unsafe { page.as_ptr().cast::<Header>().read_unaligned() };
        seq = header.seq;
        let bytes = hsize + n * rsize;
        memory
            .write(&mut *store, at, &page[..bytes])
            .map_err(|e| alloc::format!("{e}"))?;
        store.set_fuel(FUEL).map_err(err)?;
        let mut done: Option<Result<(), engine::Error>> = None;
        call(&mut || done = Some(filter.call(&mut *store, (n as i32, header.now_us as i64))));
        done.unwrap().map_err(trap)?;
        let mut back = alloc::vec![0u8; bytes];
        memory
            .read(&*store, at, &mut back)
            .map_err(|e| alloc::format!("{e}"))?;
        // Only the verdicts go back (byte 1 of each record).
        for i in 0..n {
            let v = hsize + i * rsize + 1;
            page[v] = back[v];
        }
        judged = n;
    }
}

/// `--netfilter`'s exit: 0 once detached; 134 for a trap, 152 for the CPU limit, 1 otherwise.
pub fn exit(path: &str, r: Result<i64, String>) -> i64 {
    match r {
        Ok(code) => code,
        Err(e) => {
            eprintln!("netfilter: {path}: {e}");
            if e.contains("fuel") {
                crate::wasi::OUT_OF_FUEL
            } else if e.starts_with("trap") {
                crate::wasi::TRAPPED
            } else {
                1
            }
        }
    }
}
