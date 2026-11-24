//! earlier spike: `cargo xtask aot-spike [runs]`. Wasmtime 51 without std on seOS,
//! running modules compiled ahead of time on the host (`spikes/aotc`, `spikes/aot`; their own
//! workspaces, outside seOS's dependency budget). Boots the headless build `runs` times and runs
//! the CPU benchmarks on each engine: native, wasmi (`/bin/wasm`), Wasmtime, Wasmtime with fuel.
//! The last boot also runs crash.wasm's failures under Wasmtime and reads `ps` while a module
//! runs. Medians in `target/aot-spike.json`;

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;

use super::{
    APP_TARGET, HEADLESS, Ordering, Platform, Result, SESSION_SECS, Step, boot, build, cargo,
    cpu_metrics, disk_image, kernel_install, qemu_disk, root, sh, to_json,
};

/// The spike's program, installed as `/bin/aot` while the spike runs.
pub static ELF: OnceLock<PathBuf> = OnceLock::new();

/// The modules compiled ahead of time (tests/wasm), each with and without fuel counting.
const MODULES: &[&str] = &["cpu", "crash"];

fn build_spike() -> Result<PathBuf> {
    sh(cargo()
        .args([
            "build",
            "-q",
            "--release",
            "--target",
            "wasm32-wasip1",
            "--manifest-path",
        ])
        .arg(root().join("tests/wasm/Cargo.toml")))?;
    sh(cargo()
        .args(["build", "-q", "--release", "--manifest-path"])
        .arg(root().join("spikes/aotc/Cargo.toml")))?;
    let aotc = root().join("spikes/aotc/target/release/aotc");
    let dir = root().join("target/aot");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let mut spec = Vec::new();
    for m in MODULES {
        let wasm = root().join(format!("tests/wasm/target/wasm32-wasip1/release/{m}.wasm"));
        for fuel in [false, true] {
            let name = if fuel {
                format!("{m}-fuel")
            } else {
                m.to_string()
            };
            let out = dir.join(format!("{name}.cwasm"));
            let mut c = Command::new(&aotc);
            if fuel {
                c.arg("--fuel");
            }
            sh(c.arg(&wasm).arg(&out))?;
            spec.push(format!("{name}={}", out.display()));
        }
    }
    sh(cargo()
        .current_dir(root().join("spikes/aot"))
        .env("SEL4_PREFIX", kernel_install())
        .env("AOT_MODULES", spec.join(";"))
        .args([
            "build",
            "-q",
            "--release",
            "-Zunstable-options",
            "--target",
            APP_TARGET,
        ])
        .args([
            "-Zbuild-std=core,alloc,compiler_builtins",
            "-Zbuild-std-features=compiler-builtins-mem",
        ]))?;
    Ok(root().join(format!("spikes/aot/target/{APP_TARGET}/release/aot.elf")))
}

const LOGIN: &[Step<'static>] = &[
    Step::Expect("login: "),
    Step::Send("root\r"),
    Step::Expect("Password: "),
    Step::Send("root\r"),
    Step::Expect("New password: "),
    Step::Send("root-pw\r"),
    Step::Expect(": "),
    Step::Send("root-pw\r"),
    Step::Expect("/root> "),
];

const ENGINES: &[Step<'static>] = &[
    Step::Send("cpubench\r"),
    Step::Expect("CPU native coremark "),
    Step::Expect("> "),
    Step::Send("run --memory 32 /usr/share/wasm/cpu.wasm\r"),
    Step::Expect("CPU wasmi coremark "),
    Step::Expect("> "),
    // Not waiting for the last kernel's line: a failure shows at once (missing from the table).
    Step::Send("aot --memory 32 cpu; echo @@aot=$?\r"),
    Step::Expect("@@aot="),
    Step::Expect("> "),
    Step::Send("aot --fuel 1000000000000000 --memory 32 cpu; echo @@fuel=$?\r"),
    Step::Expect("@@fuel="),
    Step::Expect("> "),
];

const SHUTDOWN: &[Step<'static>] = &[
    Step::Send("shutdown\r"),
    Step::Expect("Powering off."),
    Step::Off,
];

/// crash.wasm's failures under Wasmtime, then memory while a module runs.
const CHECKS: &[Step<'static>] = &[
    Step::Send("aot crash oob; echo code=$?\r"),
    Step::Expect("code="),
    Step::Expect("> "),
    Step::Send("aot crash stack; echo code=$?\r"),
    Step::Expect("code="),
    Step::Expect("> "),
    Step::Send("aot --fuel 2000000000 crash loop; echo code=$?\r"),
    Step::Expect("code="),
    Step::Expect("> "),
    Step::Send("aot --fuel 2000000000 crash clock; echo code=$?\r"),
    Step::Expect("code="),
    Step::Expect("> "),
    Step::Send("aot --memory 4 crash alloc; echo code=$?\r"),
    Step::Expect("code="),
    Step::Expect("> "),
    Step::Send("free\r"),
    Step::Expect("> "),
    Step::Send("aot --memory 32 cpu coremark &\r"),
    Step::Expect("ready in"),
    Step::Send("ps\r"),
    Step::Expect("aot: done"),
    Step::Send("echo @@aot\r"),
    Step::Expect("@@aot"),
    Step::Expect("> "),
    Step::Send("run --memory 32 /usr/share/wasm/cpu.wasm coremark &\r"),
    Step::Send("sleep 1; ps\r"),
    Step::Expect("CPU wasmi coremark "),
    Step::Send("echo @@wasmi\r"),
    Step::Expect("@@wasmi"),
    Step::Expect("> "),
    Step::Send("ls -l /bin/aot /bin/wasm\r"),
    Step::Expect("> "),
    Step::Send("shutdown\r"),
    Step::Expect("Powering off."),
    Step::Off,
];

pub fn spike(runs: usize) -> Result {
    HEADLESS.store(true, Ordering::Relaxed);
    let elf = build_spike()?;
    let _ = ELF.set(elf);
    SESSION_SECS.store(600, Ordering::Relaxed);
    let loader = build(Platform::Qemu, true, false)?;
    let mut samples: Vec<(String, Vec<u64>)> = Vec::new();
    for i in 1..=runs {
        disk_image(&qemu_disk(), None)?;
        let last = if i == runs { CHECKS } else { SHUTDOWN };
        let steps: Vec<Step> = LOGIN.iter().chain(ENGINES).chain(last).copied().collect();
        let out = boot(&format!("aot-spike-{i:02}"), &loader, &steps)?;
        for (k, v) in cpu_metrics(&out)? {
            match samples.iter_mut().find(|(n, _)| *n == k) {
                Some((_, vs)) => vs.push(v),
                None => samples.push((k, vec![v])),
            }
        }
        eprintln!("aot-spike run {i}/{runs}");
    }
    let medians: Vec<(&str, u64)> = samples
        .iter_mut()
        .map(|(k, vs)| {
            vs.sort_unstable();
            (k.as_str(), vs[vs.len() / 2])
        })
        .collect();
    for (k, v) in &medians {
        println!("{k:<32} {v:>10} (median of {runs})");
    }
    fs::write(root().join("target/aot-spike.json"), to_json(&medians))
        .map_err(|e| e.to_string())?;
    HEADLESS.store(false, Ordering::Relaxed);
    Ok(())
}
