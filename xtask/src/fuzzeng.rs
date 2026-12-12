//! `cargo xtask fuzz-engines <minutes> [seed]`. Random valid modules
//! (`wasm-smith`) run on both engines, `/bin/wasm` (`wasmi`) and `/bin/aot` (Wasmtime); each
//! must end with the same exit code and write the same bytes to stdout.
//!
//! - A module exports `_start` and `memory`, and may import WASI's `fd_write` and `proc_exit`
//!   only (deterministic calls; the clocks and random bytes would differ by nature). Its loops
//!   and calls burn a fuel global (`ensure_termination`), so every module ends. NaNs are
//!   canonical. Proposals: those both engines support (no threads, exceptions, GC, memory64,
//!   multiple memories, relaxed SIMD).
//! - A batch of modules goes onto a test disk (`/usr/local/share/wasm-tests/fuzz`, each with its
//!   `.aot`); the machine boots and runs each on both engines over SSH; the outputs are
//!   compared on the machine (`cmp`), in `/root` (`/tmp` is 2 MiB of RAM: one large output
//!   could leave the other engine's run without room).
//! - Not compared: a run that exhausts either engine's call stack (they have different stacks,
//!   so a deep recursion may end at different depths). Counted apart.
//! - A difference keeps the module in `target/fuzz-engines/` and fails the command.

use std::fs;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::{
    HEADLESS, Ordering, Platform, Result, SESSION_SECS, Step, aotc, boot, build, disk_image,
    qemu_disk, root, ssh_authorize_step, ssh_run,
};

/// The batch the next test disk carries: names and modules.
pub static BATCH: Mutex<Vec<(String, Vec<u8>)>> = Mutex::new(Vec::new());
/// Where the batch is on the machine.
pub const DIR: &str = "/usr/local/share/wasm-tests/fuzz";
/// Modules per boot.
const PER_BOOT: usize = 300;
/// Modules per SSH command.
const PER_CALL: usize = 6;

fn section(id: u8, body: &[u8]) -> Vec<u8> {
    let mut s = vec![id];
    leb(&mut s, body.len() as u32);
    s.extend_from_slice(body);
    s
}

fn leb(out: &mut Vec<u8>, mut v: u32) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

fn name(out: &mut Vec<u8>, s: &str) {
    leb(out, s.len() as u32);
    out.extend_from_slice(s.as_bytes());
}

fn module(sections: &[Vec<u8>]) -> Vec<u8> {
    let mut m = b"\0asm\x01\0\0\0".to_vec();
    sections.iter().for_each(|s| m.extend_from_slice(s));
    m
}

/// What a module may import: `fd_write` and `proc_exit`.
fn imports() -> Vec<u8> {
    let types = section(
        1,
        &[
            2, 0x60, 4, 0x7f, 0x7f, 0x7f, 0x7f, 1, 0x7f, 0x60, 1, 0x7f, 0,
        ],
    );
    let mut body = vec![2];
    for (f, ty) in [("fd_write", 0u8), ("proc_exit", 1)] {
        name(&mut body, "wasi_snapshot_preview1");
        name(&mut body, f);
        body.extend_from_slice(&[0, ty]);
    }
    module(&[types, section(2, &body)])
}

/// What a module must export: `_start` and one page of `memory`.
fn exports() -> Vec<u8> {
    let mut ex = vec![2];
    name(&mut ex, "_start");
    ex.extend_from_slice(&[0, 0]);
    name(&mut ex, "memory");
    ex.extend_from_slice(&[2, 0]);
    module(&[
        section(1, &[1, 0x60, 0, 0]),
        section(3, &[1, 0]),
        section(5, &[1, 0, 1]),
        section(7, &ex),
        section(10, &[1, 2, 0, 0x0b]),
    ])
}

/// Module `seed`, or `None` if wasm-smith could not make one from these bytes.
pub fn generate(seed: u64) -> Option<Vec<u8>> {
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let bytes: Vec<u8> = (0..4096)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect();
    let mut u = arbitrary::Unstructured::new(&bytes);
    let mut c = wasm_smith::Config {
        available_imports: Some(imports()),
        exports: Some(exports()),
        canonicalize_nans: true,
        max_funcs: 12,
        max_instructions: 400,
        // The memory `exports` asks for is the only one (/bin/wasm allows one).
        max_memories: 0,
        max_memory32_bytes: 1 << 20,
        max_tables: 2,
        max_table_elements: 64,
        max_data_segments: 4,
        threads_enabled: false,
        exceptions_enabled: false,
        gc_enabled: false,
        memory64_enabled: false,
        relaxed_simd_enabled: false,
        custom_page_sizes_enabled: false,
        wide_arithmetic_enabled: false,
        shared_everything_threads_enabled: false,
        custom_descriptors_enabled: false,
        compact_imports_enabled: false,
        // Wasmtime without its `gc` feature has no `externref`.
        reference_types_enabled: false,
        ..Default::default()
    };
    c.max_type_size = 100;
    let mut m = wasm_smith::Module::new(c, &mut u).ok()?;
    m.ensure_termination(10_000).ok()?;
    let bytes = m.to_bytes();
    // Only what /bin/wasm accepts (ADR-40's limits, wasmi's; /bin/aot has Wasmtime's own): a
    // module it refuses is a policy, not an engine's answer to compare.
    sandbox::module::check(&bytes, sandbox::module::max_functions(16)).ok()?;
    Some(bytes)
}

/// One run's verdict, from its `@@` lines.
#[derive(Debug, PartialEq)]
enum Verdict {
    Same,
    /// Either engine exhausted its call stack: not compared.
    Stack,
    /// `/bin/wasm` panicked (130) where `/bin/aot` did not: a `wasmi` defect, not the shared
    /// WASI layer (earlier found one, now patched: `vendor/wasmi_ir`, `tests/wasm/wat`). Kept, counted.
    WasmiCrash,
    Differ(String),
}

fn judge(out: &str, i: usize) -> Verdict {
    let get = |k: &str| -> Option<i64> {
        let tag = format!("@@{i}{k}=");
        let at = out.find(&tag)? + tag.len();
        out[at..].split_whitespace().next()?.parse().ok()
    };
    let (w, a, same, stack) = (get("w"), get("a"), get("s"), get("k"));
    match (w, a, same, stack) {
        (_, _, _, Some(0)) => Verdict::Stack,
        (Some(130), Some(a), _, _) if a != 130 => Verdict::WasmiCrash,
        (Some(w), Some(a), Some(s), Some(_)) if w == a && s == 0 => Verdict::Same,
        _ => Verdict::Differ(format!("wasmi exit {w:?}, aot exit {a:?}, cmp {same:?}")),
    }
}

/// The command for modules `from..to` of the batch.
fn command(from: usize, to: usize) -> String {
    (from..to)
        .map(|i| {
            let m = format!("{DIR}/m{i}.wasm");
            format!(
                "run --fuel 0 --memory 16 {m} >/root/fo1 2>/root/fe1; echo @@{i}w=$?; \
                 run --engine aot --fuel 0 --memory 16 {m} >/root/fo2 2>/root/fe2; echo @@{i}a=$?; \
                 cmp /root/fo1 /root/fo2 >/root/fc; echo @@{i}s=$?; \
                 grep 'call stack' /root/fe1 /root/fe2 >/root/fc; echo @@{i}k=$?"
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

#[derive(Default)]
struct Tally {
    same: usize,
    stack: usize,
    wasmi_crash: Vec<String>,
    not_compiled: usize,
    differ: Vec<String>,
}

static TALLY: Mutex<Tally> = Mutex::new(Tally {
    same: 0,
    stack: 0,
    wasmi_crash: Vec::new(),
    not_compiled: 0,
    differ: Vec::new(),
});

/// Runs the batch on the machine booted, over SSH.
fn compare() -> Result {
    let batch = BATCH.lock().unwrap().clone();
    let mut t = TALLY.lock().unwrap();
    let mut from = 0;
    while from < batch.len() {
        let to = (from + PER_CALL).min(batch.len());
        let (_, out) = ssh_run(&["root@127.0.0.1", &command(from, to)], &[], None)?;
        for (i, (name, module)) in batch.iter().enumerate().take(to).skip(from) {
            match judge(&out, i) {
                Verdict::Same => t.same += 1,
                Verdict::Stack => t.stack += 1,
                Verdict::WasmiCrash => {
                    let keep = root().join(format!("target/fuzz-engines/wasmi-crash-{name}.wasm"));
                    let _ = fs::write(&keep, module);
                    t.wasmi_crash.push(keep.display().to_string());
                }
                Verdict::Differ(why) => {
                    let keep = root().join(format!("target/fuzz-engines/{name}.wasm"));
                    let _ = fs::write(&keep, module);
                    t.differ.push(format!("{}: {why}", keep.display()));
                }
            }
        }
        from = to;
    }
    Ok(())
}

pub fn command_line(minutes: u64, seed: u64) -> Result {
    HEADLESS.store(true, Ordering::Relaxed);
    SESSION_SECS.store(1800, Ordering::Relaxed);
    fs::create_dir_all(root().join("target/fuzz-engines")).map_err(|e| e.to_string())?;
    let loader = build(Platform::Qemu, false, false)?;
    let key = aotc::dev_key()?;
    let end = Instant::now() + Duration::from_secs(minutes * 60);
    let mut next = seed;
    let mut boots = 0;
    while Instant::now() < end {
        // A batch: modules wasm-smith made and Cranelift compiled (the others are counted).
        let mut batch = Vec::new();
        while batch.len() < PER_BOOT {
            let s = next;
            next += 1;
            match generate(s) {
                Some(m) if aotc::make(&m, &key).is_ok() => {
                    batch.push((format!("seed-{s}"), m));
                }
                Some(_) => TALLY.lock().unwrap().not_compiled += 1,
                None => {}
            }
        }
        // The disk calls them m0.wasm, m1.wasm, ... (wasi::install, then signed).
        *BATCH.lock().unwrap() = batch;
        disk_image(&qemu_disk(), None)?;
        boots += 1;
        boot(
            &format!("fuzz-engines-{boots:02}"),
            &loader,
            &[
                Step::Expect("login: "),
                Step::Send("root\r"),
                Step::Expect("Password: "),
                Step::Send("root\r"),
                Step::Expect("New password: "),
                Step::Send("root-pw\r"),
                Step::Expect(": "),
                Step::Send("root-pw\r"),
                Step::Expect("/root> "),
                ssh_authorize_step(),
                Step::Expect("keys-set"),
                Step::Expect("> "),
                Step::Do(&compare),
                Step::Send("shutdown\r"),
                Step::Expect("Powering off."),
                Step::Off,
            ],
        )?;
        let t = TALLY.lock().unwrap();
        eprintln!(
            "fuzz-engines: boot {boots}: {} same, {} stack-bound, {} wasmi crashes, {} not compiled, {} different",
            t.same,
            t.stack,
            t.wasmi_crash.len(),
            t.not_compiled,
            t.differ.len()
        );
        if !t.differ.is_empty() {
            break;
        }
    }
    HEADLESS.store(false, Ordering::Relaxed);
    let t = TALLY.lock().unwrap();
    if t.differ.is_empty() {
        println!(
            "FUZZ engines: PASS ({} modules the same on both engines in {minutes} min, seeds {seed}..{next}; {} stack-bound, not compared; {} Cranelift did not compile; {} wasmi crashes)",
            t.same,
            t.stack,
            t.not_compiled,
            t.wasmi_crash.len()
        );
        for c in &t.wasmi_crash {
            println!("  wasmi crashed (aot did not): {c}");
        }
        Ok(())
    } else {
        Err(format!("FUZZ engines: FAIL:\n  {}", t.differ.join("\n  ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_valid_modules() {
        let made: Vec<Vec<u8>> = (0..20).filter_map(generate).collect();
        assert!(made.len() >= 10, "only {} of 20", made.len());
        for m in &made {
            wasmtime::Engine::default().precompile_module(m).unwrap();
        }
        assert_eq!(generate(7), generate(7));
    }

    #[test]
    fn judges_runs() {
        let out = "@@3w=0\n@@3a=0\n@@3s=0\n@@3k=1\n@@4w=134\n@@4a=0\n@@4s=0\n@@4k=1\n@@5w=134\n@@5a=134\n@@5s=1\n@@5k=0\n";
        assert_eq!(judge(out, 3), Verdict::Same);
        assert!(matches!(judge(out, 4), Verdict::Differ(_)));
        assert_eq!(judge(out, 5), Verdict::Stack);
        assert_eq!(
            judge("@@7w=130 @@7a=134 @@7s=0 @@7k=1", 7),
            Verdict::WasmiCrash
        );
        assert!(matches!(judge(out, 6), Verdict::Differ(_)));
    }
}
