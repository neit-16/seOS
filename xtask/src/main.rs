//! Build, run, test and measure the OS. The only build entry point (ADR-15).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use std::{env, fs, thread};

type Result<T = ()> = std::result::Result<T, String>;

const SEL4_URL: &str = "https://github.com/seL4/seL4";
const SEL4_TAG: &str = "17.0.0";
const SEL4_COMMIT: &str = "62e345c240a15671484530b4e6e069ce266c28d7";
const TARGET: &str = "x86_64-sel4-roottask";
const PY_DEPS: &[&str] = &[
    "jinja2",
    "lxml",
    "ply",
    "pyyaml",
    "jsonschema",
    "pyfdt",
    "guardonce",
    "pyelftools",
    "six",
    "future",
];
const QEMU_MEM_MIB: usize = 256;
// CPU model shared with VirtualBox-class hosts; flags from rust-sel4's x86_64 CI.
const QEMU_CPU: &str =
    "Nehalem,-vme,+pdpe1gb,-xsave,-xsaveopt,-xsavec,-fsgsbase,-invpcid,+syscall,+lm,enforce";
// TCG emulation on non-x86 hosts is slow; KVM boots in a few seconds.
const BOOT_TIMEOUT: Duration = Duration::from_secs(180);

/// MVP budgets from the project plan.
const BUDGETS: &[(&str, u64)] = &[
    ("init_bytes", 512 << 10),
    ("image_bytes", 32 << 20),
    ("ram_used_bytes", 16 << 20),
    // earlier target for the root task after its self-test.
    ("init_ram_bytes", 2 << 20),
    ("rust_loc", 50_000),
    ("deps", 20),
];

struct Image {
    kernel32: PathBuf,
    init: PathBuf,
}

enum Step<'a> {
    Expect(&'a str),
    #[allow(dead_code)] // used by interactive tests on
    Send(&'a str),
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let flag = |f: &str| args.iter().any(|a| a == f);
    let release = flag("--release");
    let result = match args.first().map(String::as_str) {
        Some("build") => build(release).map(drop),
        Some("run") => build(release).and_then(|image| sh(&mut qemu(&image))),
        Some("test") => test(flag("--verbose")),
        Some("check") => check(),
        Some("budget") => budget(flag("--save")),
        Some("bench") => bench(args.get(1).and_then(|n| n.parse().ok()).unwrap_or(20)),
        Some("iso") => iso().map(drop),
        Some("vbox-create") => vbox_create(),
        Some("clean") => fs::remove_dir_all(root().join("target")).map_err(|e| e.to_string()),
        _ => Err("usage: cargo xtask <build|run|test [--verbose]|check|budget [--save]|bench [runs]|iso|vbox-create|clean> [--release]".into()),
    };
    if let Err(e) = result {
        eprintln!("xtask: {e}");
        std::process::exit(1);
    }
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_owned()
}

fn sh(cmd: &mut Command) -> Result {
    let status = cmd
        .status()
        .map_err(|e| format!("{:?}: {e}", cmd.get_program()))?;
    status
        .success()
        .then_some(())
        .ok_or_else(|| format!("{:?} failed: {status}", cmd.get_program()))
}

fn has_tool(name: &str) -> bool {
    Command::new(name)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

fn build(release: bool) -> Result<Image> {
    let kernel32 = build_kernel()?;
    let init = build_init(release)?;
    Ok(Image { kernel32, init })
}

fn kernel_install() -> PathBuf {
    root().join("target/kernel/install")
}

/// Fetches the pinned seL4 source, then configures and builds it with `kernel/config.cmake`.
fn build_kernel() -> Result<PathBuf> {
    let root = root();
    let src = root.join("kernel/seL4");
    if !src.exists() {
        sh(Command::new("git")
            .args(["clone", "--depth", "1", "--branch", SEL4_TAG, SEL4_URL])
            .arg(&src))?;
    }
    let head = Command::new("git")
        .arg("-C")
        .arg(&src)
        .args(["rev-parse", "HEAD"])
        .output();
    let head = head
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default();
    if head != SEL4_COMMIT {
        return Err(format!(
            "kernel/seL4 is at {head}, expected {SEL4_TAG} ({SEL4_COMMIT}); delete it to refetch"
        ));
    }

    let venv = root.join(".venv");
    if !venv.join("bin/python").exists() {
        sh(Command::new("python3").args(["-m", "venv"]).arg(&venv))?;
        sh(Command::new(venv.join("bin/pip"))
            .args(["install", "-q"])
            .args(PY_DEPS))?;
    }
    let path = format!(
        "{}:{}",
        venv.join("bin").display(),
        env::var("PATH").unwrap_or_default()
    );

    let prefix = ["x86_64-linux-gnu-", "x86_64-elf-"]
        .into_iter()
        .find(|p| has_tool(&format!("{p}gcc")))
        .ok_or("no x86_64 cross compiler (x86_64-linux-gnu-gcc or x86_64-elf-gcc) in PATH")?;

    let config = root.join("kernel/config.cmake");
    let build = root.join("target/kernel/build");
    let ninja_file = build.join("build.ninja");
    // `cmake -C` only seeds the cache, so a changed config needs a fresh build directory.
    if !ninja_file.exists() || mtime(&config) > mtime(&ninja_file) {
        let _ = fs::remove_dir_all(&build);
        sh(Command::new("cmake")
            .env("PATH", &path)
            .args(["-G", "Ninja", "-C"])
            .arg(&config)
            .arg("-S")
            .arg(&src)
            .arg("-B")
            .arg(&build)
            .arg(format!("-DCROSS_COMPILER_PREFIX={prefix}"))
            .arg(format!(
                "-DCMAKE_INSTALL_PREFIX={}",
                kernel_install().display()
            )))?;
    }
    sh(Command::new("ninja")
        .env("PATH", &path)
        .arg("-C")
        .arg(&build)
        .arg("install")
        .stdout(Stdio::null()))?;

    // QEMU's -kernel multiboot loader only accepts 32-bit ELF.
    let kernel32 = root.join("target/kernel/kernel32.elf");
    sh(Command::new(format!("{prefix}objcopy"))
        .args(["-O", "elf32-i386"])
        .arg(kernel_install().join("bin/kernel.elf"))
        .arg(&kernel32))?;
    Ok(kernel32)
}

fn mtime(path: &Path) -> Option<std::time::SystemTime> {
    fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn cargo() -> Command {
    let mut cmd = Command::new(env::var("CARGO").unwrap_or_else(|_| "cargo".into()));
    cmd.current_dir(root());
    cmd
}

/// `cargo <subcommand>` for the OS crates on the seL4 target.
fn cargo_sel4(subcommand: &str) -> Command {
    let mut cmd = cargo();
    cmd.env("SEL4_PREFIX", kernel_install())
        .args([
            subcommand,
            "-Zunstable-options",
            "-p",
            "init",
            "--target",
            TARGET,
        ])
        .args([
            "-Zbuild-std=core,alloc,compiler_builtins",
            "-Zbuild-std-features=compiler-builtins-mem",
        ]);
    cmd
}

fn build_init(release: bool) -> Result<PathBuf> {
    let mut cmd = cargo_sel4("build");
    if release {
        cmd.arg("--release");
    }
    sh(&mut cmd)?;
    let profile = if release { "release" } else { "debug" };
    Ok(root()
        .join("target")
        .join(TARGET)
        .join(profile)
        .join("init.elf"))
}

fn kvm() -> bool {
    cfg!(target_os = "linux") && cfg!(target_arch = "x86_64") && Path::new("/dev/kvm").exists()
}

fn qemu(image: &Image) -> Command {
    let mut cmd = Command::new("qemu-system-x86_64");
    cmd.args([
        "-machine",
        "q35",
        "-cpu",
        QEMU_CPU,
        "-m",
        &format!("{QEMU_MEM_MIB}M"),
    ])
    .args(["-nographic", "-serial", "mon:stdio", "-kernel"])
    .arg(&image.kernel32)
    .arg("-initrd")
    .arg(&image.init);
    if kvm() {
        cmd.args(["-accel", "kvm"]);
    }
    cmd
}

/// Boots the image, runs `steps` against the serial console and returns everything printed.
fn boot(image: &Image, steps: &[Step]) -> Result<String> {
    let mut child = qemu(image)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("qemu-system-x86_64: {e}"))?;
    let mut stdout = child.stdout.take().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = stdout.read(&mut buf) {
            if tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });

    let deadline = Instant::now() + BOOT_TIMEOUT;
    let (mut out, mut cursor) = (String::new(), 0);
    let mut result = Ok(());
    'steps: for step in steps {
        match step {
            Step::Send(input) => {
                if let Err(e) = stdin.write_all(input.as_bytes()) {
                    result = Err(format!("writing to qemu: {e}"));
                    break;
                }
            }
            Step::Expect(want) => loop {
                if let Some(pos) = out[cursor..].find(want) {
                    cursor += pos + want.len();
                    break;
                }
                let left = deadline.saturating_duration_since(Instant::now());
                match rx.recv_timeout(left) {
                    Ok(chunk) => out.push_str(&String::from_utf8_lossy(&chunk)),
                    Err(_) => {
                        result = Err(format!("timed out waiting for {want:?}"));
                        break 'steps;
                    }
                }
            },
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    match result {
        Ok(()) => Ok(out),
        Err(e) => {
            let tail: Vec<&str> = out.lines().rev().take(30).collect();
            let tail: Vec<&str> = tail.into_iter().rev().collect();
            Err(format!(
                "{e}\n--- last serial output ---\n{}",
                tail.join("\n")
            ))
        }
    }
}

fn metrics(out: &str) -> Vec<(String, u64)> {
    out.lines()
        .filter_map(|l| l.trim().strip_prefix("METRIC ")?.split_once('='))
        .filter_map(|(k, v)| Some((k.to_owned(), v.trim().parse().ok()?)))
        .collect()
}

fn test(verbose: bool) -> Result {
    let image = build(false)?;
    let start = Instant::now();
    let out = boot(
        &image,
        &[
            Step::Expect("Hello from Rust root task"),
            Step::Expect("RESOURCE SELFTEST: PASS"),
            Step::Expect("INIT READY"),
        ],
    )?;
    if verbose {
        print!("{out}");
    }
    println!("boot test: PASS ({:.1}s)", start.elapsed().as_secs_f64());

    // A panic must report its location and message, then stop.
    let dir = root().join("target/panic-test");
    sh(cargo_sel4("build")
        .args(["--features", "panic-test", "--target-dir"])
        .arg(&dir))?;
    let init = dir.join(TARGET).join("debug/init.elf");
    let panicking = Image { init, ..image };
    boot(
        &panicking,
        &[
            Step::Expect("panicked at servers/init/src/main.rs"),
            Step::Expect("panic-test requested"),
        ],
    )?;
    println!("panic test: PASS");
    Ok(())
}

/// Definition of Done code checks.
fn check() -> Result {
    build_kernel()?; // libsel4 headers are needed to type-check the OS crates
    sh(cargo().args(["fmt", "--all", "--check"]))?;
    sh(cargo().args(["clippy", "--", "-D", "warnings"]))?; // host crates (default-members)
    sh(cargo_sel4("clippy").args(["--", "-D", "warnings"]))?;
    sh(cargo().arg("test"))
}

fn budget(save: bool) -> Result {
    let image = build(true)?;
    let out = boot(&image, &[Step::Expect("INIT READY")])?;
    let metrics = metrics(&out);
    let metric = |name: &str| {
        metrics
            .iter()
            .find(|(k, _)| k == name)
            .map(|&(_, v)| v)
            .ok_or_else(|| format!("init did not report {name}"))
    };
    let free = metric("ram_free_bytes")?;
    let size = |p: &Path| {
        fs::metadata(p)
            .map(|m| m.len())
            .map_err(|e| format!("{}: {e}", p.display()))
    };
    let init = size(&image.init)?;
    let values = [
        ("init_bytes", init),
        (
            "image_bytes",
            size(&kernel_install().join("bin/kernel.elf"))? + init,
        ),
        (
            "ram_used_bytes",
            ((QEMU_MEM_MIB as u64) << 20).saturating_sub(free),
        ),
        ("init_ram_bytes", metric("init_ram_bytes")?),
        ("rust_loc", rust_loc(&root())?),
        ("deps", deps(&root())?),
    ];

    let baseline = fs::read_to_string(root().join("budget.json")).unwrap_or_default();
    let mut over = Vec::new();
    println!(
        "{:<16} {:>12} {:>12} {:>9}",
        "metric", "value", "budget", "vs base"
    );
    for &(name, value) in &values {
        let limit = BUDGETS
            .iter()
            .find(|(n, _)| *n == name)
            .map(|&(_, l)| l)
            .unwrap();
        let change = json_get(&baseline, name)
            .filter(|&b| b > 0)
            .map(|b| (value as f64 / b as f64 - 1.0) * 100.0);
        let shown = change
            .map(|c| format!("{c:+.1}%"))
            .unwrap_or_else(|| "-".into());
        let flag = if value > limit {
            "  OVER BUDGET"
        } else if change.is_some_and(|c| c > 5.0) {
            "  >5%: explain in report"
        } else {
            ""
        };
        println!("{name:<16} {value:>12} {limit:>12} {shown:>9}{flag}");
        if value > limit {
            over.push(name);
        }
    }
    let json = to_json(&values);
    fs::write(root().join("target/budget.json"), &json).map_err(|e| e.to_string())?;
    if save {
        fs::write(root().join("budget.json"), &json).map_err(|e| e.to_string())?;
        println!("saved budget.json as the new baseline");
    }
    if over.is_empty() {
        Ok(())
    } else {
        Err(format!("over budget: {}", over.join(", ")))
    }
}

/// Non-blank, non-comment lines of our own Rust code (xtask excluded).
fn rust_loc(root: &Path) -> Result<u64> {
    fn walk(dir: &Path, total: &mut u64) {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, total);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let text = fs::read_to_string(&path).unwrap_or_default();
                *total += text
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty() && !l.starts_with("//"))
                    .count() as u64;
            }
        }
    }
    let mut total = 0;
    for dir in ["servers", "crates", "drivers", "apps"] {
        walk(&root.join(dir), &mut total);
    }
    Ok(total)
}

/// Counts third-party `[workspace.dependencies]` (our own `path =` crates are not counted);
/// every dependency must be declared there and in docs/deps.md.
fn deps(root: &Path) -> Result<u64> {
    let manifest = fs::read_to_string(root.join("Cargo.toml")).map_err(|e| e.to_string())?;
    let names: Vec<&str> = section(&manifest, "[workspace.dependencies]")
        .filter(|l| !l.contains("path ="))
        .filter_map(|l| l.split_once('=').map(|(k, _)| k.trim()))
        .collect();
    let doc = fs::read_to_string(root.join("docs/deps.md")).unwrap_or_default();
    let undocumented: Vec<&&str> = names
        .iter()
        .filter(|n| !doc.contains(&format!("`{n}`")))
        .collect();
    if !undocumented.is_empty() {
        return Err(format!(
            "dependencies missing from docs/deps.md: {undocumented:?}"
        ));
    }
    for member in ["servers", "crates", "drivers", "apps", "xtask"] {
        for manifest in manifests(&root.join(member)) {
            let text = fs::read_to_string(&manifest).unwrap_or_default();
            if let Some(line) = section(&text, "[dependencies]")
                .find(|l| l.contains('=') && !l.contains("workspace"))
            {
                return Err(format!(
                    "{}: `{line}` must use a [workspace.dependencies] entry",
                    manifest.display()
                ));
            }
        }
    }
    Ok(names.len() as u64)
}

fn section<'a>(text: &'a str, header: &str) -> impl Iterator<Item = &'a str> {
    text.lines()
        .map(str::trim)
        .skip_while(move |l| *l != header)
        .skip(1)
        .take_while(|l| !l.starts_with('['))
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
}

fn manifests(dir: &Path) -> Vec<PathBuf> {
    let direct = dir.join("Cargo.toml");
    if direct.exists() {
        return vec![direct];
    }
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .flat_map(|e| manifests(&e.path()))
        .collect()
}

fn to_json(values: &[(&str, u64)]) -> String {
    let body: Vec<String> = values
        .iter()
        .map(|(k, v)| format!("  \"{k}\": {v}"))
        .collect();
    format!("{{\n{}\n}}\n", body.join(",\n"))
}

fn json_get(json: &str, key: &str) -> Option<u64> {
    let rest = &json[json.find(&format!("\"{key}\""))? + key.len() + 2..];
    rest.trim_start_matches([':', ' '])
        .split([',', '\n', '}'])
        .next()?
        .trim()
        .parse()
        .ok()
}

fn bench(runs: usize) -> Result {
    if !kvm() {
        println!(
            "WARNING: no KVM (QEMU TCG emulation): timings are NOT valid and are not compared to budgets."
        );
    }
    let image = build(true)?;
    let mut samples: Vec<(String, Vec<u64>)> = Vec::new();
    for i in 1..=runs {
        let out = boot(&image, &[Step::Expect("INIT READY")])?;
        for (k, v) in metrics(&out)
            .into_iter()
            .filter(|(k, _)| k.ends_with("_us"))
        {
            match samples.iter_mut().find(|(n, _)| *n == k) {
                Some((_, vs)) => vs.push(v),
                None => samples.push((k, vec![v])),
            }
        }
        eprint!("\rbench run {i}/{runs}");
    }
    eprintln!();
    let medians: Vec<(&str, u64)> = samples
        .iter_mut()
        .map(|(k, vs)| {
            vs.sort_unstable();
            (k.as_str(), vs[vs.len() / 2])
        })
        .collect();
    for (k, v) in &medians {
        println!("{k:<20} {v:>10} (median of {runs})");
    }
    fs::write(root().join("target/bench.json"), to_json(&medians)).map_err(|e| e.to_string())
}

/// Bootable BIOS ISO for VirtualBox: GRUB2 loads the 64-bit kernel and init via multiboot2.
fn iso() -> Result<PathBuf> {
    let mkrescue = env::var("GRUB_MKRESCUE").unwrap_or_else(|_| "grub-mkrescue".into());
    if !has_tool(&mkrescue) {
        return Err(format!(
            "{mkrescue} not found (needs GRUB for i386-pc and xorriso; set GRUB_MKRESCUE to override)"
        ));
    }
    let image = build(true)?;
    let dir = root().join("target/iso");
    let boot = dir.join("boot");
    fs::create_dir_all(boot.join("grub")).map_err(|e| e.to_string())?;
    let copy = |from: &Path, name: &str| {
        fs::copy(from, boot.join(name))
            .map(drop)
            .map_err(|e| e.to_string())
    };
    copy(&kernel_install().join("bin/kernel.elf"), "kernel.elf")?;
    copy(&image.init, "init.elf")?;
    let cfg = "set timeout=0\nset default=0\nmenuentry \"os\" {\n  multiboot2 /boot/kernel.elf\n  module2 /boot/init.elf\n  boot\n}\n";
    fs::write(boot.join("grub/grub.cfg"), cfg).map_err(|e| e.to_string())?;
    let iso = root().join("target/os.iso");
    sh(Command::new(&mkrescue).arg("-o").arg(&iso).arg(&dir))?;
    println!("{}", iso.display());
    Ok(iso)
}

/// Creates the VirtualBox VM with the ADR-7 device set (run on an x86_64 host with VirtualBox 7.x).
fn vbox_create() -> Result {
    let iso = iso()?;
    let name = "sel4-os";
    let serial = root().join("target/vbox-serial.log");
    let vbox = |args: &[&str]| sh(Command::new("VBoxManage").args(args));
    vbox(&[
        "createvm",
        "--name",
        name,
        "--ostype",
        "Other_64",
        "--register",
    ])?;
    vbox(&[
        "modifyvm",
        name,
        "--memory",
        "256",
        "--cpus",
        "1",
        "--chipset",
        "ich9",
        "--ioapic",
        "on",
        "--firmware",
        "bios",
        "--graphicscontroller",
        "vmsvga",
        "--vram",
        "16",
        "--nic1",
        "nat",
        "--nictype1",
        "82540EM",
        "--mouse",
        "ps2",
        "--audio-enabled",
        "off",
        "--uart1",
        "0x3F8",
        "4",
        "--uartmode1",
        "file",
        &serial.display().to_string(),
    ])?;
    vbox(&[
        "storagectl",
        name,
        "--name",
        "SATA",
        "--add",
        "sata",
        "--controller",
        "IntelAhci",
    ])?;
    vbox(&[
        "storageattach",
        name,
        "--storagectl",
        "SATA",
        "--port",
        "0",
        "--device",
        "0",
        "--type",
        "dvddrive",
        "--medium",
        &iso.display().to_string(),
    ])?;
    println!("created VM {name}; start it with: VBoxManage startvm {name} --type headless");
    println!("serial log: {}", serial.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_metrics() {
        let out = "noise\nMETRIC a_us=12\r\nMETRIC bad=x\n METRIC b=3\n";
        assert_eq!(metrics(out), vec![("a_us".into(), 12), ("b".into(), 3)]);
    }

    #[test]
    fn json_round_trip() {
        let json = to_json(&[("x", 1), ("y_bytes", 4096)]);
        assert_eq!(json_get(&json, "y_bytes"), Some(4096));
        assert_eq!(json_get(&json, "x"), Some(1));
        assert_eq!(json_get(&json, "z"), None);
    }

    #[test]
    fn reads_toml_section() {
        let toml = "[a]\nx = 1\n[workspace.dependencies]\n# c\nsel4 = { git = \"u\" }\n\n[profile]\ny = 2\n";
        let keys: Vec<&str> = section(toml, "[workspace.dependencies]").collect();
        assert_eq!(keys, vec!["sel4 = { git = \"u\" }"]);
    }
}
