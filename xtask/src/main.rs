//! Build, run, test and measure the OS. The only build entry point (ADR-15).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{OnceLock, mpsc};

static DISK_SIZE_MIB: OnceLock<u64> = OnceLock::new();

fn disk_sectors() -> u64 {
    DISK_SIZE_MIB.get().copied().unwrap_or(DISK_MIB) << 11
}
use std::time::{Duration, Instant};
use std::{env, fs, thread};

type Result<T = ()> = std::result::Result<T, String>;

struct Repo {
    dir: &'static str,
    url: &'static str,
    commit: &'static str,
}

/// seL4 17.0.0, plus kernel/patches (ADR-17).
const SEL4: Repo = Repo {
    dir: "kernel/seL4",
    url: "https://github.com/seL4/seL4",
    commit: "62e345c240a15671484530b4e6e069ce266c28d7",
};
/// elfloader and CMake helpers; master at the 17.0.0 release.
const SEL4_TOOLS: Repo = Repo {
    dir: "kernel/seL4_tools",
    url: "https://github.com/seL4/seL4_tools",
    commit: "6493e0c6fab360eb81a8115a49c9ca7bc280c48a",
};
/// Only libcpio, which the elfloader links against.
const UTIL_LIBS: Repo = Repo {
    dir: "kernel/util_libs",
    url: "https://github.com/seL4/util_libs",
    commit: "ef49a397b7044fc38b609a99a8c6265a97913b8e",
};
const TARGET: &str = "aarch64-sel4-roottask";
/// Programs started by init (not the root task).
const APP_TARGET: &str = "aarch64-sel4";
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
    "libarchive-c",
    "typing_extensions",
];
/// Must match `QEMU_MEMORY` in kernel/config.cmake: the kernel's memory map comes from that DTB.
const QEMU_MEM_MIB: usize = 256;
const BOOT_TIMEOUT: Duration = Duration::from_secs(120);
const VM: &str = "seOS";
/// The VM's UART 1 is a TCP server on this host port: xtask reads output and sends input.
const VBOX_SERIAL_PORT: &str = "6001";
/// Default disk size (`--disk-mib` changes it): a 64 MiB EFI partition, the rest ext2.
const DISK_MIB: u64 = 160;
const ESP_FIRST: u64 = 2048; // 1 MiB aligned
const ESP_SECTORS: u64 = 64 << 11;

/// Speed budgets from the project plan, checked by `bench` when timings are valid.
const SPEED_BUDGETS: &[(&str, u64)] = &[
    ("read_0_ns", 2_000),
    ("read_64k_ns", 20_000),
    ("spawn_exit_us", 5_000),
    // VM start to the shell's prompt, self-tests excluded.
    ("boot_to_prompt_us", 1_000_000),
    // it: `ls -l` of 1,000 files, open + read 4 KB cached, uncached sequential read.
    ("fs_ls_1000_us", 100_000),
    ("fs_open_read_ns", 50_000),
    // it: Enter to the first line of `ls`; `cat | grep | wc -l` on 10 MiB.
    ("ls_first_line_us", 10_000),
    ("pipe_10mib_ms", 1_000),
    // ping to the NAT gateway; TCP download at least 20 MB/s (a minimum: `_mbps`).
    ("ping_gateway_us", 1_000),
    ("net_tcp_mbps", 20),
];

/// MVP budgets from the project plan.
const BUDGETS: &[(&str, u64)] = &[
    ("init_bytes", 512 << 10),
    ("image_bytes", 32 << 20),
    ("ram_used_bytes", 16 << 20),
    // earlier target for the root task after its self-test.
    ("init_ram_bytes", 2 << 20),
    // the shell (release, stripped).
    ("shell_bytes", 256 << 10),
    // /bin/core, and everything in /bin.
    ("core_bytes", 512 << 10),
    ("bin_bytes", 2 << 20),
    ("rust_loc", 50_000),
    ("deps", 20),
    // M1: the system's size on the disk.
    ("system_disk_bytes", 16 << 20),
];

#[derive(Clone, Copy, PartialEq)]
enum Platform {
    /// QEMU `virt` with the DTB QEMU dumps; booted directly with `-kernel`.
    Qemu,
    /// VirtualBox ARMv8Virtual with kernel/vbox-arm.dts; booted by UEFI from disk (ADR-16).
    Vbox,
}

impl Platform {
    fn name(self) -> &'static str {
        match self {
            Platform::Qemu => "qemu",
            Platform::Vbox => "vbox",
        }
    }
}

enum Step<'a> {
    Expect(&'a str),
    Send(&'a str),
    /// Runs a host command (e.g. presses the VM's power button).
    Do(&'a dyn Fn() -> Result),
    /// Waits for the machine to power off: the console closes or `alive` fails.
    Off,
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let flag = |f: &str| args.iter().any(|a| a == f);
    if let Some(mib) = args
        .iter()
        .skip_while(|a| *a != "--disk-mib")
        .nth(1)
        .and_then(|m| m.parse().ok())
    {
        let _ = DISK_SIZE_MIB.set(mib);
    }
    let release = flag("--release");
    let platform = match args.iter().skip_while(|a| *a != "--platform").nth(1) {
        Some(p) if p == "vbox" => Ok(Platform::Vbox),
        Some(p) if p != "qemu" => Err(format!("unknown platform {p:?} (qemu or vbox)")),
        _ => Ok(Platform::Qemu),
    };
    let result = platform.and_then(|platform| match args.first().map(String::as_str) {
        Some("build") => build(platform, release, false).map(drop),
        Some("run") if platform == Platform::Vbox => vbox_run(release, None, false),
        Some("run") => build(platform, release, false).and_then(|loader| sh(&mut qemu(&loader))),
        Some("test") => test(flag("--verbose")),
        Some("check") => check(),
        Some("budget") => budget(flag("--save")),
        Some("bench") => bench(
            args.get(1).and_then(|n| n.parse().ok()).unwrap_or(20),
            flag("--save"),
        ),
        Some("image") => image(release, false).map(|disk| println!("{}", disk.display())),
        Some("disk") => build_apps()
            .and_then(|()| disk_image(&qemu_disk(), None))
            .map(|()| println!("{}", qemu_disk().display())),
        Some("vbox-create") => vbox_create(),
        Some("vbox-test") => vbox_test(),
        Some("m1") => m1(platform),
        Some("setup") => setup(),
        Some("clean") => fs::remove_dir_all(root().join("target")).map_err(|e| e.to_string()),
        _ => Err("usage: cargo xtask <setup|build|run|test [--verbose]|check|budget [--save]|bench [runs] [--save]|image|disk|vbox-create|vbox-test|m1|clean> [--platform qemu|vbox] [--release] [--disk-mib N]".into()),
    });
    if let Err(e) = result {
        eprintln!("xtask: {e}");
        if e.contains("No such file or directory") || e.contains("required") {
            eprintln!(
                "hint: `cargo xtask setup` checks every tool this needs and says how to install it"
            );
        }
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

fn stdout(cmd: &mut Command) -> Result<String> {
    let out = cmd
        .output()
        .map_err(|e| format!("{:?}: {e}", cmd.get_program()))?;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// This xtask run's console logs, kept after the run: logs/<date-time>-<command>/.
fn log_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let stamp = stdout(Command::new("date").arg("+%Y%m%d-%H%M%S")).unwrap_or_default();
        let command = env::args().nth(1).unwrap_or_default();
        root().join("logs").join(format!("{stamp}-{command}"))
    })
}

/// A host tool; e2fsprogs is keg-only on Homebrew, so its sbin directory is looked in first.
fn tool(name: &str) -> Command {
    let keg = Path::new("/opt/homebrew/opt/e2fsprogs/sbin").join(name);
    Command::new(if keg.exists() {
        keg
    } else {
        PathBuf::from(name)
    })
}

fn has_tool(name: &str) -> bool {
    tool(name)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

fn git(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir);
    cmd
}

/// Clones `repo` at its pinned commit if missing, and refuses any other commit.
fn fetch(repo: &Repo) -> Result<PathBuf> {
    let dir = root().join(repo.dir);
    if !dir.exists() {
        // Only the pinned commit, not the whole history: much faster on a first setup.
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        sh(git(&dir).args(["init", "-q"]))?;
        let fetched = sh(git(&dir).args(["fetch", "-q", "--depth", "1", repo.url, repo.commit]));
        if let Err(e) = fetched.and_then(|()| sh(git(&dir).args(["checkout", "-q", "FETCH_HEAD"])))
        {
            let _ = fs::remove_dir_all(&dir);
            return Err(e);
        }
    }
    let head = stdout(git(&dir).args(["rev-parse", "HEAD"]))?;
    if head != repo.commit {
        return Err(format!(
            "{} is at {head}, expected {}; delete it to refetch",
            repo.dir, repo.commit
        ));
    }
    Ok(dir)
}

/// Applies kernel/patches (ADR-17) to a clean seL4 checkout, or checks they are exactly what is applied.
fn patch_kernel(src: &Path) -> Result {
    let mut patches: Vec<PathBuf> = fs::read_dir(root().join("kernel/patches"))
        .map_err(|e| e.to_string())?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "patch"))
        .collect();
    patches.sort();
    let quiet_diff = |cmd: &mut Command| {
        cmd.args(["diff", "--quiet"])
            .status()
            .is_ok_and(|s| s.success())
    };
    // Find how many of the patches the checkout already has (a clean checkout has none), by
    // building HEAD + the first k patches in a scratch index and comparing; then apply the rest.
    // Anything else is a local change we must not overwrite.
    let index = root().join("target/kernel-expected.index");
    fs::create_dir_all(root().join("target")).map_err(|e| e.to_string())?;
    let scratch = || {
        let mut cmd = git(src);
        cmd.env("GIT_INDEX_FILE", &index);
        cmd
    };
    sh(scratch().args(["read-tree", "HEAD"]))?;
    let mut applied = None;
    for k in 0..=patches.len() {
        if k > 0 {
            sh(scratch().args(["apply", "--cached"]).arg(&patches[k - 1]))?;
        }
        if quiet_diff(&mut scratch()) {
            applied = Some(k);
        }
    }
    let k =
        applied.ok_or("kernel/seL4 has changes other than kernel/patches; delete it to refetch")?;
    // One at a time: later patches touch lines next to earlier ones.
    patches[k..]
        .iter()
        .try_for_each(|p| sh(git(src).arg("apply").arg(p)))
}

/// Host tools: the program to probe and how to install it (macOS; the README has Linux names).
const TOOLS: &[(&str, &str)] = &[
    ("cmake", "brew install cmake"),
    ("ninja", "brew install ninja"),
    ("python3", "brew install python"),
    ("dtc", "brew install dtc"),
    ("mformat", "brew install mtools"),
    ("mke2fs", "brew install e2fsprogs"),
    ("qemu-system-aarch64", "brew install qemu"),
];

/// Checks every host tool, fetches the pinned seL4 sources, applies the kernel patches and
/// creates the Python venv. `brew bundle` installs all the tools at once.
fn setup() -> Result {
    let mut missing: Vec<&str> = TOOLS
        .iter()
        .filter(|(tool, _)| !has_tool(tool))
        .map(|&(_, hint)| hint)
        .collect();
    if cross_prefix().is_err() {
        missing.push("brew install messense/macos-cross-toolchains/aarch64-unknown-linux-gnu");
    }
    if !missing.is_empty() {
        return Err(format!(
            "missing tools; install them all with `brew bundle`, or one by one:\n  {}",
            missing.join("\n  ")
        ));
    }
    let src = fetch(&SEL4)?;
    patch_kernel(&src)?;
    fetch(&SEL4_TOOLS)?;
    fetch(&UTIL_LIBS)?;
    build_path()?; // venv and GNU cpio
    match stdout(Command::new("VBoxManage").arg("--version")) {
        Ok(v) if !v.is_empty() => println!("VirtualBox {v}"),
        _ => {
            println!("VirtualBox not found: only needed for vbox-*; brew install --cask virtualbox")
        }
    }
    println!("setup done; next: cargo xtask run");
    Ok(())
}

fn kernel_install() -> PathBuf {
    root().join("target/kernel/install")
}

/// PATH for the kernel build: the Python venv with seL4's build dependencies, and GNU cpio
/// (the elfloader archive needs `cpio --append`, which macOS's bsdcpio lacks).
fn build_path() -> Result<String> {
    let root = root();
    let venv = root.join(".venv");
    let stamp = venv.join("xtask-deps.txt");
    if fs::read_to_string(&stamp).ok().as_deref() != Some(&PY_DEPS.join(" ")) {
        if !venv.join("bin/python").exists() {
            sh(Command::new("python3").args(["-m", "venv"]).arg(&venv))?;
        }
        sh(Command::new(venv.join("bin/pip"))
            .args(["install", "-q"])
            .args(PY_DEPS))?;
        fs::write(&stamp, PY_DEPS.join(" ")).map_err(|e| e.to_string())?;
    }
    let mut dirs = vec![venv.join("bin")];
    dirs.extend(
        ["/opt/homebrew/opt/cpio/bin", "/usr/local/opt/cpio/bin"]
            .map(PathBuf::from)
            .into_iter()
            .filter(|d| d.exists()),
    );
    let path = env::join_paths(
        dirs.into_iter()
            .chain(env::split_paths(&env::var_os("PATH").unwrap_or_default())),
    )
    .map_err(|e| e.to_string())?;
    let path = path.to_string_lossy().into_owned();
    let cpio = stdout(Command::new("cpio").arg("--version").env("PATH", &path));
    if !cpio.is_ok_and(|v| v.contains("GNU")) {
        return Err("GNU cpio is required (brew install cpio)".into());
    }
    Ok(path)
}

fn cross_prefix() -> Result<&'static str> {
    // linux-gnu first: the EFI elfloader links as a shared object.
    ["aarch64-linux-gnu-", "aarch64-elf-"]
        .into_iter()
        .find(|p| has_tool(&format!("{p}gcc")))
        .ok_or_else(|| {
            "an aarch64 cross compiler is required (aarch64-linux-gnu-gcc or aarch64-elf-gcc)"
                .into()
        })
}

/// Configures (when an input changed) and builds `target` of the CMake project `src`.
fn cmake_ninja(src: &Path, build: &Path, defs: &[String], target: &str) -> Result {
    let root = root();
    let path = build_path()?;
    let mut inputs = vec![
        root.join("kernel/config.cmake"),
        root.join("kernel/CMakeLists.txt"),
        root.join("kernel/vbox-arm.dts"),
        qemu_dtb(),
    ];
    inputs.extend(
        fs::read_dir(root.join("kernel/patches"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path()),
    );
    let ninja_file = build.join("build.ninja");
    // `cmake -C` only seeds the cache, so a changed input needs a fresh build directory.
    if !ninja_file.exists() || inputs.iter().any(|i| mtime(i) > mtime(&ninja_file)) {
        let _ = fs::remove_dir_all(build);
        sh(Command::new("cmake")
            .env("PATH", &path)
            .args(["-G", "Ninja", "-C"])
            .arg(root.join("kernel/config.cmake"))
            .arg("-S")
            .arg(src)
            .arg("-B")
            .arg(build)
            .arg(format!("-DCROSS_COMPILER_PREFIX={}", cross_prefix()?))
            .args(defs)
            .stdout(Stdio::null()))?;
    }
    // Quiet on success; ninja prints compiler errors on stdout, so show it on failure.
    let out = Command::new("ninja")
        .env("PATH", &path)
        .arg("-C")
        .arg(build)
        .arg(target)
        .output()
        .map_err(|e| format!("ninja: {e}"))?;
    if !out.status.success() {
        let log = String::from_utf8_lossy(&out.stdout);
        return Err(with_tail(format!("ninja {target} failed"), &log));
    }
    Ok(())
}

/// Builds and installs the standalone kernel: libsel4 and its config for the Rust crates.
fn build_libsel4() -> Result {
    let src = fetch(&SEL4)?;
    patch_kernel(&src)?;
    let prefix = format!("-DCMAKE_INSTALL_PREFIX={}", kernel_install().display());
    cmake_ninja(
        &src,
        &root().join("target/kernel/build"),
        &[prefix],
        "install",
    )
}

fn mtime(path: &Path) -> Option<std::time::SystemTime> {
    fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn cargo() -> Command {
    let mut cmd = Command::new(env::var("CARGO").unwrap_or_else(|_| "cargo".into()));
    cmd.current_dir(root());
    cmd
}

/// `cargo <subcommand>` for `init` on the root task target. It embeds the programs it starts,
/// so `build_apps` must have run.
fn cargo_sel4(subcommand: &str) -> Command {
    let mut cmd = cargo();
    cmd.env("SEL4_PREFIX", kernel_install())
        .env("DEMO_ELF", app_elf("demo"))
        .env("UI_ELF", app_elf("ui"))
        .env("DEVICES_ELF", app_elf("devices"))
        .env("FS_ELF", app_elf("fs"))
        .env("LOGIN_SHA256", digest("login").0)
        .env("LOGIN_LEN", digest("login").1.to_string())
        .env("NET_SHA256", digest("net").0)
        .env("NET_LEN", digest("net").1.to_string())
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

/// SHA-256 (hex) and length of a program `init` trusts by its image: `login` runs as root
/// (ADR-23), `net` gets the network card (ADR-24). Zeros when it is not built yet (`check`
/// before `build`).
fn digest(program: &str) -> (String, usize) {
    use sha2::{Digest, Sha256};
    match fs::read(app_elf(program)) {
        Ok(elf) => {
            let hash: String = Sha256::digest(&elf)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            (hash, elf.len())
        }
        Err(_) => ("0".repeat(64), 0),
    }
}

/// `cargo <subcommand>` for the programs `init` starts (always release: they are embedded).
fn cargo_app(subcommand: &str) -> Command {
    let mut cmd = cargo();
    cmd.env("SEL4_PREFIX", kernel_install())
        .args([subcommand, "-Zunstable-options", "--target", APP_TARGET])
        .args([
            "-p",
            "demo",
            "-p",
            "ui",
            "-p",
            "devices",
            "-p",
            "shell",
            "-p",
            "fs",
            "-p",
            "coreutils",
            "-p",
            "sample",
            "-p",
            "bench",
            "-p",
            "login",
            "-p",
            "net",
        ])
        .args([
            "--release",
            "-Zbuild-std=core,alloc,compiler_builtins",
            "-Zbuild-std-features=compiler-builtins-mem",
        ]);
    cmd
}

/// A program `init` embeds: the sample programs (`demo`) and the system servers.
fn app_elf(name: &str) -> PathBuf {
    root()
        .join("target")
        .join(APP_TARGET)
        .join("release")
        .join(format!("{name}.elf"))
}

fn build_apps() -> Result {
    sh(&mut cargo_app("build"))
}

/// `selftest`: `init` runs its self-tests and prints METRIC lines (test, budget, bench).
fn build_init(release: bool, selftest: bool) -> Result<PathBuf> {
    build_apps()?;
    let mut cmd = cargo_sel4("build");
    if release {
        cmd.arg("--release");
    }
    if selftest {
        cmd.args(["--features", "selftest"]);
    }
    sh(&mut cmd)?;
    let profile = if release { "release" } else { "debug" };
    Ok(root()
        .join("target")
        .join(TARGET)
        .join(profile)
        .join("init.elf"))
}

/// Builds kernel, init and the elfloader image that carries both (ADR-15); returns the image.
fn build(platform: Platform, release: bool, selftest: bool) -> Result<PathBuf> {
    build_libsel4()?;
    let init = build_init(release, selftest)?;
    boot_image(platform, &init)
}

fn boot_image(platform: Platform, init: &Path) -> Result<PathBuf> {
    let root = root();
    fetch(&SEL4_TOOLS)?;
    fetch(&UTIL_LIBS)?;
    let dir = root.join("target").join(platform.name());
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    // A fixed path, so a different init needs no reconfigure. Not fs::copy: on macOS it keeps the
    // source's mtime, and ninja would then miss a switch back to an older init.
    let rootserver = dir.join("rootserver.elf");
    fs::read(init)
        .and_then(|elf| fs::write(&rootserver, elf))
        .map_err(|e| format!("{}: {e}", init.display()))?;
    let mut defs = vec![format!("-DROOTSERVER={}", rootserver.display())];
    if platform == Platform::Qemu {
        if !qemu_disk().exists() {
            disk_image(&qemu_disk(), None)?;
        }
        dump_qemu_dtb()?;
        defs.push(format!("-DQEMU_DTB={}", qemu_dtb().display()));
    }
    if platform == Platform::Vbox {
        defs.push(format!(
            "-DKernelCustomDTS={}",
            root.join("kernel/vbox-arm.dts").display()
        ));
        defs.push("-DElfloaderImage=efi".into());
    }
    let build = dir.join("boot");
    cmake_ninja(&root.join("kernel"), &build, &defs, "elfloader")?;
    Ok(build.join("elfloader/elfloader"))
}

/// Hardware acceleration for an aarch64 guest on this host, if any.
fn accel() -> Option<&'static str> {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("hvf")
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64"))
        && Path::new("/dev/kvm").exists()
    {
        Some("kvm")
    } else {
        None
    }
}

/// The disk QEMU attaches as an NVMe drive. `run` keeps it between boots (made when missing);
/// `test`, `budget` and `bench` start from a fresh one; `cargo xtask disk` makes a fresh one.
fn qemu_disk() -> PathBuf {
    root().join("target/qemu/disk.img")
}

/// The machine QEMU emulates, with `machine` added to the `-machine` options. The same
/// arguments dump the device tree the kernel is built with (ADR-16): the PCIe layout depends on
/// the accelerator (Hypervisor.framework guests get the low ECAM at 0x3f000000, TCG the high one).
fn qemu_machine(machine: &str) -> Command {
    let mut cmd = Command::new("qemu-system-aarch64");
    cmd.args(["-machine", &format!("virt,gic-version=3{machine}")])
        .args(["-m", &format!("{QEMU_MEM_MIB}M"), "-nographic"])
        .arg("-drive")
        .arg(format!(
            "file={},if=none,id=d0,format=raw",
            qemu_disk().display()
        ))
        .args(["-device", "nvme,drive=d0,serial=os0,addr=0x2"])
        // user-mode networking like VirtualBox's NAT, with the guest's port 80 at
        // the host's 8080. Slot 6 shares slot 2's INTx line, as the NIC and the disk do on
        // VirtualBox, so the shared-interrupt path runs on both targets (ADR-24).
        .args(["-netdev", "user,id=n0,hostfwd=tcp::8080-:80"])
        .args(["-device", "virtio-net-pci,netdev=n0,addr=0x6"]);
    match accel() {
        Some(accel) => cmd.args(["-accel", accel, "-cpu", "host"]),
        None => cmd.args(["-cpu", "cortex-a72"]),
    };
    cmd
}

fn qemu(loader: &Path) -> Command {
    let mut cmd = qemu_machine("");
    cmd.args(["-serial", "mon:stdio", "-kernel"]).arg(loader);
    cmd
}

fn qemu_dtb() -> PathBuf {
    root().join("target/qemu/qemu.dtb")
}

/// Dumps the device tree of the machine `qemu()` runs; rewritten only when it changed, since a
/// new file makes the kernel reconfigure and rebuild.
fn dump_qemu_dtb() -> Result {
    let dtb = qemu_dtb();
    let fresh = dtb.with_extension("dtb.new");
    let _ = fs::create_dir_all(dtb.parent().unwrap());
    sh(qemu_machine(&format!(",dumpdtb={}", fresh.display())).stdout(Stdio::null()))?;
    let new = fs::read(&fresh).map_err(|e| format!("{}: {e}", fresh.display()))?;
    if fs::read(&dtb).ok().as_ref() != Some(&new) {
        fs::write(&dtb, new).map_err(|e| e.to_string())?;
    }
    let _ = fs::remove_file(fresh);
    Ok(())
}

/// Boots the image on QEMU, runs `steps` against the serial console and returns everything
/// printed; the output is kept in `log_dir()/<log>.log`.
/// The test host's HTTP server for `netbench`: `GET /bytes/<n>` answers `n` bytes.
/// The guest reaches it at 10.0.2.2:18081 through QEMU's user networking or VirtualBox's NAT.
fn host_server() -> Result {
    use std::io::{Read, Write};
    static STARTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    if STARTED.get().is_some() {
        return Ok(());
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:18081")
        .map_err(|e| format!("test HTTP server on port 18081: {e}"))?;
    std::thread::spawn(move || {
        for mut conn in listener.incoming().flatten() {
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && conn.read(&mut byte).is_ok_and(|n| n == 1) {
                head.push(byte[0]);
            }
            let head = String::from_utf8_lossy(&head);
            let n: usize = head
                .split_whitespace()
                .nth(1)
                .and_then(|p| p.strip_prefix("/bytes/"))
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
            let _ = write!(
                conn,
                "HTTP/1.1 200 OK\r\nContent-Length: {n}\r\nConnection: close\r\n\r\n"
            );
            let block = vec![b'x'; 64 << 10];
            let mut left = n;
            while left > 0 {
                let k = left.min(block.len());
                if conn.write_all(&block[..k]).is_err() {
                    break;
                }
                left -= k;
            }
        }
    });
    let _ = STARTED.set(());
    Ok(())
}

/// The M1 demo (`docs/demo/m1-script.md`): steps 2, 4, 6, 7, 8 and 10 of the first release
/// demo, on a normal (not test) build, with a power off and a second boot.
fn m1(platform: Platform) -> Result {
    let first = m1_first_boot();
    let second = [
        Step::Expect("login: "),
        Step::Send("alice\r"),
        Step::Expect("Password: "),
        Step::Send("alice-pw\r"),
        Step::Expect("/home/alice> "),
        Step::Send("cat work/keep.txt\r"),
        Step::Expect("saved before power off"),
        Step::Send("sudo shutdown\r"),
        Step::Expect("[sudo] password for alice: "),
        Step::Send("alice-pw\r"),
        Step::Expect("Powering off."),
        Step::Off,
    ];
    match platform {
        Platform::Qemu => {
            let loader = build(Platform::Qemu, false, false)?;
            disk_image(&qemu_disk(), None)?;
            boot("m1-first-boot", &loader, &first)?;
            boot("m1-second-boot", &loader, &second)?;
        }
        Platform::Vbox => {
            vbox_session("m1-first-boot", Some(false), &first)?;
            vbox_session("m1-second-boot", None, &second)?;
        }
    }
    println!("M1 demo: PASS");
    Ok(())
}

fn m1_first_boot() -> Vec<Step<'static>> {
    vec![
        // Step 2: log in; a wrong password is refused.
        Step::Expect("login: "),
        Step::Send("alice\r"),
        Step::Expect("Password: "),
        Step::Send("wrong\r"),
        Step::Expect("Login incorrect"),
        Step::Expect("login: "),
        Step::Send("alice\r"),
        Step::Expect("Password: "),
        Step::Send("alice\r"),
        Step::Expect("New password: "),
        Step::Send("alice-pw\r"),
        Step::Expect("Retype new password: "),
        Step::Send("alice-pw\r"),
        Step::Expect("/home/alice> "),
        // Step 4: files, processes, a pipe, redirection.
        Step::Send("mkdir work; cd work\r"),
        Step::Expect("/home/alice/work> "),
        Step::Send("echo hi > a.txt; cp a.txt b.txt; mv b.txt c.txt\r"),
        Step::Expect("> "),
        Step::Send("ls | grep txt\r"),
        Step::Expect("c.txt"),
        Step::Send("cat a.txt\r"),
        Step::Expect("hi"),
        Step::Send("rm c.txt; ls\r"),
        Step::Expect("a.txt"),
        Step::Expect("> "),
        Step::Send("ps\r"),
        Step::Expect("net"),
        Step::Expect("> "),
        Step::Send("counter 100\r"),
        Step::Expect("counter: 2"),
        Step::Send("\x03"),
        Step::Expect("> "),
        Step::Send("kill 1\r"),
        Step::Expect("kill: no such process: 1"),
        // Step 6: the network through the NAT.
        Step::Send("ifconfig\r"),
        Step::Expect("inet 10.0.2.15/24 (DHCP)"),
        Step::Expect("> "),
        Step::Send("ping -c 5 8.8.8.8\r"),
        Step::Expect("reply from 8.8.8.8"),
        Step::Expect("ping statistics"),
        Step::Expect("> "),
        Step::Send("fetch http://example.com | grep title\r"),
        Step::Expect("<title>Example Domain</title>"),
        Step::Expect("> "),
        // Step 7: a program that crashes, one that eats its memory; the system stays.
        Step::Send("crash\r"),
        Step::Expect("killed"),
        Step::Expect("> "),
        Step::Send("hog\r"),
        Step::Expect("hog: out of memory after"),
        Step::Expect("> "),
        Step::Send("echo still alive\r"),
        Step::Expect("still alive"),
        // Step 8: another user's file is refused.
        Step::Send("cat /home/bob/notes.txt\r"),
        Step::Expect("cat: /home/bob/notes.txt: permission denied"),
        // Step 10: write a file, power off (the next boot reads it back).
        Step::Send("echo \"saved before power off\" > keep.txt\r"),
        Step::Expect("> "),
        Step::Send("sudo shutdown\r"),
        Step::Expect("[sudo] password for alice: "),
        Step::Send("alice-pw\r"),
        Step::Expect("Powering off."),
        Step::Off,
    ]
}

fn httpd_check() -> Result {
    host_get("Hello from seOS")
}

/// `GET /` from the guest's web server through the host's port 8080 (QEMU's hostfwd,
/// VirtualBox's NAT port forwarding); the page must contain `want`.
fn host_get(want: &str) -> Result {
    use std::io::{Read, Write};
    let mut s =
        std::net::TcpStream::connect("127.0.0.1:8080").map_err(|e| format!("port 8080: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| e.to_string())?;
    s.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .map_err(|e| e.to_string())?;
    let mut page = String::new();
    s.read_to_string(&mut page).map_err(|e| e.to_string())?;
    if page.starts_with("HTTP/1.1 200") && page.contains(want) {
        println!("host fetched the guest's web page through port 8080");
        Ok(())
    } else {
        Err(format!("http://localhost:8080/ answered {page:?}"))
    }
}

fn boot(log: &str, loader: &Path, steps: &[Step]) -> Result<String> {
    let mut child = qemu(loader)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("qemu-system-aarch64: {e}"))?;
    let stdout = child.stdout.take().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let result = drive(log, stdout, &mut stdin, steps, &mut || Ok(()));
    let _ = child.kill();
    let _ = child.wait();
    result
}

/// Runs `steps` against a serial console (QEMU's stdio, VirtualBox's TCP serial port): waits for
/// each expected string in order, sends input. `alive` is polled every second while waiting, to
/// fail fast when the machine stops. Returns everything printed, and saves it, pass or fail, to
/// `log_dir()/<log>.log`.
fn drive(
    log: &str,
    mut console: impl Read + Send + 'static,
    input: &mut impl Write,
    steps: &[Step],
    alive: &mut dyn FnMut() -> Result,
) -> Result<String> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = console.read(&mut buf) {
            if tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let deadline = Instant::now() + BOOT_TIMEOUT;
    let (mut out, mut cursor) = (String::new(), 0);
    // Bytes of a UTF-8 character cut between two reads, kept for the next one.
    let mut partial: Vec<u8> = Vec::new();
    let mut take = |out: &mut String, chunk: Vec<u8>| {
        partial.extend(chunk);
        let valid = match std::str::from_utf8(&partial) {
            Ok(_) => partial.len(),
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(_) => partial.len(),
        };
        out.push_str(&String::from_utf8_lossy(&partial[..valid]));
        partial.drain(..valid);
    };
    let mut result = Ok(());
    'steps: for step in steps {
        match step {
            Step::Send(text) => {
                if let Err(e) = input
                    .write_all(text.as_bytes())
                    .and_then(|()| input.flush())
                {
                    result = Err(format!("writing to the console: {e}"));
                    break;
                }
            }
            Step::Do(action) => {
                if let Err(e) = action() {
                    result = Err(e);
                    break;
                }
            }
            Step::Off => loop {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    result = Err("timed out waiting for the machine to power off".into());
                    break 'steps;
                }
                match rx.recv_timeout(left.min(Duration::from_secs(1))) {
                    Ok(chunk) => take(&mut out, chunk),
                    Err(mpsc::RecvTimeoutError::Timeout) if alive().is_ok() => {}
                    Err(_) => break,
                }
            },
            Step::Expect(want) => loop {
                if let Some(pos) = out[cursor..].find(want) {
                    cursor += pos + want.len();
                    break;
                }
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    result = Err(format!("timed out waiting for {want:?}"));
                    break 'steps;
                }
                match rx.recv_timeout(left.min(Duration::from_secs(1))) {
                    Ok(chunk) => take(&mut out, chunk),
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if let Err(e) = alive() {
                            result = Err(e);
                            break 'steps;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        result = Err(format!("console closed while waiting for {want:?}"));
                        break 'steps;
                    }
                }
            },
        }
    }
    let path = log_dir().join(format!("{log}.log"));
    let mut text = out.clone();
    if let Err(e) = &result {
        text.push_str(&format!("\n--- FAILED: {e}\n"));
    }
    if let Err(e) = fs::create_dir_all(log_dir()).and_then(|()| fs::write(&path, text)) {
        eprintln!("xtask: cannot save {}: {e}", path.display());
    }
    match result {
        Ok(()) => Ok(out),
        Err(e) => Err(format!(
            "{}\nfull log: {}",
            with_tail(e, &out),
            path.display()
        )),
    }
}

/// 10 KB of junk for the shell: control bytes, stray escapes, printable text; no Enter, and no
/// Ctrl+A (QEMU's monitor escape) or Ctrl+C.
fn junk_input() -> String {
    let mut x: u32 = 1;
    (0..10_000)
        .map(|_| {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            ((x >> 16) % 128) as u8 as char
        })
        .filter(|c| !matches!(c, '\r' | '\n' | '\x01' | '\x03'))
        .collect()
}

/// 1,000 characters typed as ten lines, then `end` (none may be lost).
fn typed_input() -> String {
    let line: String = ('a'..='z').cycle().take(100).collect();
    format!("{}end\r", format!("{line}\r").repeat(10))
}

/// The boot test and the demo, driven through the shell with console input (the same
/// on QEMU and VirtualBox). Ends by powering the machine off from the shell.
fn demo_steps<'a>(typed: &'a str, junk: &'a str) -> Vec<Step<'a>> {
    vec![
        Step::Expect("Hello from Rust root task"),
        Step::Expect("RESOURCE SELFTEST: PASS"),
        Step::Expect("NVME SELFTEST: PASS"),
        Step::Expect("PROCESS TESTS: PASS"),
        Step::Expect("INIT READY"),
        Step::Expect("METRIC prompt_us="),
        // the first login of root must choose a new password.
        Step::Expect("login: "),
        Step::Send("root\r"),
        Step::Expect("Password: "),
        Step::Send("root\r"),
        Step::Expect("You must choose a new password."),
        Step::Expect("New password: "),
        Step::Send("root-pw\r"),
        Step::Expect("Retype new password: "),
        Step::Send("root-pw\r"),
        Step::Expect("Password changed."),
        Step::Expect("/root> "),
        Step::Send("cd /\r"),
        Step::Expect("/> "),
        // built-ins, programs, Ctrl+C, completion, history, `$?`.
        Step::Send("help\r"),
        Step::Expect("Programs in /bin"),
        Step::Send("counter 3\r"),
        Step::Expect("counter: 3"),
        Step::Expect("> "),
        Step::Send("counter 100\r"),
        Step::Expect("counter: 2"),
        Step::Send("\x03"),
        Step::Expect("^C"),
        Step::Expect("> "),
        Step::Send("echo status $?\r"),
        Step::Expect("status 130"),
        // Keys typed before the shell's prompt would land in the ending program's line mode.
        Step::Expect("> "),
        Step::Send("cou\t"),
        Step::Expect("counter"),
        Step::Send(" 1\r"),
        Step::Expect("counter: 1"),
        Step::Expect("> "),
        Step::Send("\x1b[A\r"),
        Step::Expect("counter: 1"),
        Step::Expect("> "),
        Step::Send("ps\r"),
        Step::Expect("server"),
        Step::Expect("shell"),
        Step::Send("kill 99999\r"),
        Step::Expect("kill: no such process: 99999"),
        Step::Send("free\r"),
        Step::Expect(" KiB"),
        Step::Send("uptime\r"),
        Step::Expect("up 0h"),
        Step::Send("date\r"),
        Step::Expect(" UTC"),
        Step::Send("xyz\r"),
        Step::Expect("command not found: xyz"),
        // PCIe bus 0 enumerated by devices; both VMs have an NVMe disk.
        Step::Send("lspci\r"),
        Step::Expect("NVMe"),
        Step::Expect("> "),
        // Garbage must not hurt the shell: unknown escapes, control bytes, an open quote.
        Step::Send("\x1b[99~\x1b[Z\x1bOQ\x02\x07\x7f\x7f\"unclosed\r"),
        Step::Expect("unterminated quote"),
        // 10 KB of junk, then Ctrl+C (twice: a stray ESC may swallow the first) cancels the line.
        Step::Send(junk),
        Step::Do(&|| {
            thread::sleep(Duration::from_secs(2));
            Ok(())
        }),
        Step::Send("\x03\x03echo still alive\r"),
        Step::Expect("still alive"),
        // a crashing program is removed; the shell carries on.
        Step::Send("crash\r"),
        Step::Expect("(crash): data access fault"),
        Step::Expect("> "),
        // console input to the foreground program, sleep, wall clock, spawn/wait.
        Step::Send("greet\r"),
        Step::Expect("What is your name?"),
        Step::Send("Alice\r"),
        Step::Expect("Hello, Alice!"),
        Step::Expect("Time now:"),
        Step::Expect("> "),
        Step::Send("typing\r"),
        Step::Expect("Type, then a line with: end"),
        Step::Send(typed),
        Step::Expect("typed 1000 chars"),
        Step::Expect("> "),
        Step::Send("parent\r"),
        Step::Expect("parent: child"),
        Step::Expect("> "),
        // files on the disk (ext2) and in /tmp (RAM); the prompt shows the directory.
        Step::Send("mkdir docs\r"),
        Step::Send("cd docs\r"),
        Step::Expect("/docs> "),
        Step::Send("echo \"xin chao\" > note.txt\r"),
        Step::Send("ls -l\r"),
        Step::Expect("note.txt"),
        Step::Send("cat note.txt\r"),
        Step::Expect("xin chao"),
        Step::Send("cp note.txt copy.txt\r"),
        Step::Send("mv copy.txt renamed.txt\r"),
        Step::Send("touch empty\r"),
        Step::Send("ls\r"),
        Step::Expect("renamed.txt"),
        Step::Send("rm renamed.txt empty\r"),
        Step::Send("cd ..\r"),
        Step::Expect("/> "),
        Step::Send("echo temp >> /tmp/t.txt\r"),
        Step::Send("cat /tmp/t.txt\r"),
        Step::Expect("temp"),
        Step::Send("rm docs\r"),
        Step::Expect("rm: docs: is a directory"),
        Step::Send("cat /nosuch\r"),
        Step::Expect("cat: /nosuch: no such file or directory"),
        Step::Send("df\r"),
        Step::Expect("MOUNTED ON"),
        // A crash of fs: init starts it again and reconnects the shell.
        Step::Send("sync\r"),
        Step::Send("fscrash\r"),
        Step::Expect("fs started again"),
        Step::Expect("fs: / is ext2"),
        Step::Send("cat /docs/note.txt\r"),
        Step::Expect("xin chao"),
        Step::Expect("> "),
        // the editor, pipes, redirections, environment, programs from the disk.
        Step::Send("edit /home/hello.txt\r"),
        Step::Expect("^S Save"),
        Step::Send("xin chao ban\rch\u{e0}o bu\u{1ed5}i s\u{e1}ng"),
        Step::Send("\x13"),
        Step::Expect("Saved 2 lines"),
        Step::Send("\x11"),
        Step::Expect("> "),
        Step::Send("cat /home/hello.txt | grep chao | wc -l\r"),
        Step::Expect("\n1"),
        Step::Send("ls /bin | sort > /home/apps.txt && head -n 3 /home/apps.txt\r"),
        Step::Expect("cat"),
        Step::Send("wc -l < /home/hello.txt\r"),
        Step::Expect("\n2"),
        Step::Send("cat /nope 2> /home/err.txt; cat /home/err.txt\r"),
        Step::Expect("cat: /nope: no such file or directory"),
        Step::Send("false || echo fallback && echo chained\r"),
        Step::Expect("fallback"),
        Step::Expect("chained"),
        Step::Send("export GREETING=xin; env | grep GREETING; echo $GREETING-$?\r"),
        Step::Expect("GREETING=xin"),
        Step::Expect("xin-0"),
        Step::Send("which ls; find /home -name \"*.txt\"\r"),
        Step::Expect("/bin/ls"),
        Step::Expect("/home/apps.txt"),
        Step::Send("cp /home/sample /bin/hi && hi one\r"),
        Step::Expect("Hello from hi"),
        Step::Expect("argument 1: one"),
        Step::Send("cd /home; ./sample; cd /\r"),
        Step::Expect("Hello from ./sample"),
        Step::Send("echo text > /home/notprog; /home/notprog\r"),
        Step::Expect("/home/notprog: permission denied"),
        Step::Send("chmod 755 /home/notprog; /home/notprog\r"),
        Step::Expect("/home/notprog: not a valid program"),
        Step::Send("pipebench\r"),
        Step::Expect("pipebench: done"),
        // accounts and permissions. `exit` ends the session: back to the login screen.
        Step::Send("exit\r"),
        Step::Expect("login: "),
        Step::Send("nobody\r"),
        Step::Expect("Password: "),
        Step::Send("x\r"),
        Step::Expect("Login incorrect"),
        Step::Expect("login: "),
        Step::Send("alice\r"),
        Step::Expect("Password: "),
        Step::Send("alice\r"),
        Step::Expect("New password: "),
        Step::Send("alice-pw\r"),
        Step::Expect("Retype new password: "),
        Step::Send("alice-pw\r"),
        Step::Expect("/home/alice> "),
        Step::Send("id; echo top secret > secret.txt; chmod 600 secret.txt; ls -l\r"),
        Step::Expect("uid=1000(alice) gid=100(users)"),
        Step::Expect("-rw------- alice    users"),
        Step::Send("cat /etc/users\r"),
        Step::Expect("cat: /etc/users: permission denied"),
        Step::Send("sudo whoami\r"),
        Step::Expect("[sudo] password for alice: "),
        Step::Send("alice-pw\r"),
        Step::Expect("root"),
        Step::Expect("> "),
        Step::Send("exit\r"),
        Step::Expect("login: "),
        Step::Send("bob\r"),
        Step::Expect("Password: "),
        Step::Send("bob\r"),
        Step::Expect("New password: "),
        Step::Send("bob-pw\r"),
        Step::Expect("Retype new password: "),
        Step::Send("bob-pw\r"),
        Step::Expect("/home/bob> "),
        Step::Send("cat /home/alice/secret.txt\r"),
        Step::Expect("cat: /home/alice/secret.txt: permission denied"),
        Step::Send("rm /home/alice/secret.txt; touch /bin/evil\r"),
        Step::Expect("rm: /home/alice/secret.txt: permission denied"),
        Step::Expect("touch: /bin/evil: permission denied"),
        Step::Send("sudo ls\r"),
        Step::Expect("sudo: bob is not allowed to run commands as root"),
        Step::Send("sectest\r"),
        Step::Expect("SECURITY TESTS: PASS"),
        Step::Send("svc restart fs; logs\r"),
        Step::Expect("svc: permission denied (root only)"),
        Step::Expect("/var/log/system.log: permission denied"),
        Step::Send("exit\r"),
        Step::Expect("login: "),
        Step::Send("root\r"),
        Step::Expect("Password: "),
        Step::Send("root-pw\r"),
        Step::Expect("/root> "),
        Step::Send("cat /home/alice/secret.txt\r"),
        Step::Expect("top secret"),
        // restart the file system service; files stay readable. Its log says so.
        Step::Send("svc list\r"),
        Step::Expect("fs         running"),
        Step::Send("svc restart fs\r"),
        Step::Expect("fs restarted"),
        Step::Send("cat /home/alice/secret.txt\r"),
        Step::Expect("top secret"),
        // The other services start again too: time and the console keep working.
        Step::Send("svc restart devices; sleep 1; echo slept\r"),
        Step::Expect("devices restarted"),
        Step::Expect("slept"),
        Step::Send("svc restart ui\r"),
        Step::Expect("ui restarted"),
        Step::Send("echo console back\r"),
        Step::Expect("console back"),
        Step::Send("logs | grep svc:\r"),
        Step::Expect("svc: restarting fs (asked by pid"),
        // the network, as root (it; the maintainer allows the real Internet).
        Step::Send("ifconfig\r"),
        Step::Expect("inet 10.0.2.15/24 (DHCP)"),
        Step::Send("ping -c 3 10.0.2.2\r"),
        Step::Expect("reply from 10.0.2.2: seq=1"),
        Step::Expect("3 sent, 3 received"),
        // ping reads the keyboard (for Ctrl+C) until it ends: wait for the prompt.
        Step::Expect("> "),
        Step::Send("ping -c 6 8.8.8.8\r"),
        Step::Expect("reply from 8.8.8.8"),
        Step::Expect("ping statistics"),
        Step::Expect("> "),
        Step::Send("fetch -o /tmp/example.html http://example.com\r"),
        Step::Expect("fetch: HTTP/1.1 200 OK"),
        Step::Send("grep title /tmp/example.html\r"),
        Step::Expect("<title>Example Domain</title>"),
        Step::Send("fetch https://example.com\r"),
        Step::Expect("HTTPS is not supported yet"),
        Step::Send("netbench\r"),
        Step::Expect("netbench: "),
        Step::Send("netcrash\r"),
        Step::Expect("netcrash: the open connection got an error (Closed)"),
        Step::Expect("netcrash: network back after"),
        Step::Send("httpd 80\r"),
        Step::Expect("httpd: serving /var/www on port 80"),
        Step::Do(&httpd_check),
        Step::Expect(" GET / 200"),
        Step::Send("\x03"),
        Step::Expect("> "),
        Step::Send("logs | grep nobody; logs | grep sudo:\r"),
        Step::Expect("login: failed for \"nobody\""),
        Step::Expect("sudo: alice runs whoami"),
        Step::Expect("sudo: bob refused (not in admin): ls"),
        Step::Expect("> "),
        // The machine restarts and boots to the shell again.
        Step::Send("reboot\r"),
        Step::Expect("Restarting."),
        Step::Expect("Hello from Rust root task"),
        Step::Expect("INIT READY"),
        // The new password survived the restart, as did the file; /tmp did not.
        Step::Expect("login: "),
        Step::Send("root\r"),
        Step::Expect("Password: "),
        Step::Send("root-pw\r"),
        Step::Expect("/root> "),
        Step::Send("cat /docs/note.txt\r"),
        Step::Expect("xin chao"),
        Step::Send("cat /tmp/t.txt\r"),
        Step::Expect("no such file or directory"),
        Step::Send("shutdown\r"),
        Step::Expect("Powering off."),
        Step::Off,
    ]
}

/// Boots to the prompt, presses the power button, and waits for the machine to power off.
fn power_button_steps(press: &dyn Fn() -> Result) -> Vec<Step<'_>> {
    vec![
        Step::Expect("INIT READY"),
        Step::Expect("login: "),
        Step::Do(press),
        Step::Off,
    ]
}

fn with_tail(e: String, out: &str) -> String {
    let tail: Vec<&str> = out.lines().rev().take(30).collect();
    let tail: Vec<&str> = tail.into_iter().rev().collect();
    format!("{e}\n--- last output ---\n{}", tail.join("\n"))
}

fn metrics(out: &str) -> Vec<(String, u64)> {
    out.lines()
        .filter_map(|l| l.trim().strip_prefix("METRIC ")?.split_once('='))
        .filter_map(|(k, v)| Some((k.to_owned(), v.trim().parse().ok()?)))
        .collect()
}

fn test(verbose: bool) -> Result {
    let loader = build(Platform::Qemu, false, true)?;
    host_server()?;
    disk_image(&qemu_disk(), None)?;
    let start = Instant::now();
    let (typed, junk) = (typed_input(), junk_input());
    let out = boot("demo", &loader, &demo_steps(&typed, &junk))?;
    if verbose {
        print!("{out}");
    }
    println!("boot test: PASS ({:.1}s)", start.elapsed().as_secs_f64());
    // The file written in the demo is on the disk, and the host's fsck finds no error.
    let note = host_check(&qemu_disk(), "/docs/note.txt")?;
    if note != "xin chao\n" {
        return Err(format!("/docs/note.txt on the disk holds {note:?}"));
    }
    println!("disk check on the host: PASS (e2fsck clean, /docs/note.txt read back)");

    // QEMU's monitor shares the console (`mon:stdio`): Ctrl+A c switches to it.
    let press = || Ok(());
    let mut steps = power_button_steps(&press);
    steps[2] = Step::Send("\x01csystem_powerdown\r");
    boot("power-button", &loader, &steps)?;
    println!("power button test: PASS");

    // A panic must report its location and message, then stop.
    let dir = root().join("target/panic-test");
    sh(cargo_sel4("build")
        .args(["--features", "panic-test", "--target-dir"])
        .arg(&dir))?;
    let loader = boot_image(Platform::Qemu, &dir.join(TARGET).join("debug/init.elf"))?;
    boot(
        "panic",
        &loader,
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
    build_libsel4()?; // libsel4 headers are needed to type-check the OS crates
    sh(cargo().args(["fmt", "--all", "--check"]))?;
    sh(cargo().args(["clippy", "--", "-D", "warnings"]))?; // host crates (default-members)
    build_apps()?;
    sh(cargo_app("clippy").args(["--", "-D", "warnings"]))?;
    sh(cargo_sel4("clippy").args(["--", "-D", "warnings"]))?;
    sh(cargo().arg("test"))
}

fn budget(save: bool) -> Result {
    let loader = build(Platform::Qemu, true, true)?;
    disk_image(&qemu_disk(), None)?;
    let out = boot("budget", &loader, &[Step::Expect("INIT READY")])?;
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
    let values = [
        (
            "init_bytes",
            size(&root().join("target/qemu/rootserver.elf"))?,
        ),
        // The elfloader image carries kernel, DTB and init.
        ("image_bytes", size(&loader)?),
        (
            "ram_used_bytes",
            ((QEMU_MEM_MIB as u64) << 20).saturating_sub(free),
        ),
        ("init_ram_bytes", metric("init_ram_bytes")?),
        ("shell_bytes", size(&app_elf("shell"))?),
        ("core_bytes", size(&app_elf("coreutils"))?),
        (
            "bin_bytes",
            dir_size(&root().join("target/qemu/rootfs/bin"))?,
        ),
        // M1: the system on the disk (everything in the system partition's tree).
        (
            "system_disk_bytes",
            tree_size(&root().join("target/qemu/rootfs"))?,
        ),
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

/// Total size of the files in `dir`.
/// Bytes of the files under `dir`, subdirectories included.
fn tree_size(dir: &Path) -> Result<u64> {
    let mut total = 0;
    for e in fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let e = e.map_err(|e| e.to_string())?;
        let m = e.metadata().map_err(|e| e.to_string())?;
        total += if m.is_dir() {
            tree_size(&e.path())?
        } else {
            m.len()
        };
    }
    Ok(total)
}

fn dir_size(dir: &Path) -> Result<u64> {
    let mut total = 0;
    for e in fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        total += e
            .and_then(|e| e.metadata())
            .map_err(|e| e.to_string())?
            .len();
    }
    Ok(total)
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

fn bench(runs: usize, save: bool) -> Result {
    if accel().is_none() {
        println!(
            "WARNING: no HVF/KVM (QEMU TCG emulation): timings are NOT valid and are not compared to budgets."
        );
    }
    let loader = build(Platform::Qemu, true, true)?;
    host_server()?;
    let mut samples: Vec<(String, Vec<u64>)> = Vec::new();
    for i in 1..=runs {
        disk_image(&qemu_disk(), None)?;
        let out = boot(
            &format!("bench-{i:02}"),
            &loader,
            &[
                Step::Expect("METRIC prompt_us="),
                Step::Expect("login: "),
                Step::Send("root\r"),
                Step::Expect("Password: "),
                Step::Send("root\r"),
                Step::Expect("New password: "),
                Step::Send("root-pw\r"),
                Step::Expect("Retype new password: "),
                Step::Send("root-pw\r"),
                Step::Expect("/root> "),
                Step::Send("fsbench\r"),
                Step::Expect("fsbench: done"),
                Step::Send("pipebench\r"),
                Step::Expect("pipebench: done"),
                Step::Send("netbench\r"),
                Step::Expect("netbench: "),
                Step::Expect("> "),
            ],
        )?;
        let mut m = metrics(&out);
        let get = |k: &str| m.iter().find(|(n, _)| n == k).map(|&(_, v)| v);
        if let (Some(prompt), Some(tests)) = (get("prompt_us"), get("selftest_us")) {
            m.push(("boot_to_prompt_us".into(), prompt.saturating_sub(tests)));
        }
        for (k, v) in m.into_iter().filter(|(k, _)| {
            k.ends_with("_us") || k.ends_with("_ns") || k.ends_with("_ms") || k.ends_with("_mbps")
        }) {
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
    let mut over = Vec::new();
    for &(k, v) in &medians {
        let budget = SPEED_BUDGETS.iter().find(|(n, _)| *n == k).map(|&(_, b)| b);
        // Rates are minimums, times maximums.
        let over_budget = |b: u64| if k.ends_with("_mbps") { v < b } else { v > b };
        let flag = match budget {
            Some(b) if over_budget(b) => {
                over.push(k);
                format!("  OVER BUDGET ({b})")
            }
            Some(b) => format!("  budget {b}"),
            None => String::new(),
        };
        println!("{k:<20} {v:>10} (median of {runs}){flag}");
    }
    let json = to_json(&medians);
    fs::write(root().join("target/bench.json"), &json).map_err(|e| e.to_string())?;
    if save {
        fs::write(root().join("bench.json"), &json).map_err(|e| e.to_string())?;
        println!("saved bench.json as the new baseline");
    }
    if over.is_empty() || accel().is_none() {
        Ok(())
    } else {
        Err(format!("over speed budget: {}", over.join(", ")))
    }
}

/// CRC-32 (IEEE), as GPT requires.
fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

/// A zeroed disk of `sectors` 512-byte sectors with a GPT holding one EFI system partition
/// over sectors `first..=last` (protective MBR, primary and backup tables).
fn gpt(sectors: u64, parts: &[(u64, u64)]) -> Vec<u8> {
    // GUIDs in GPT byte order (first three fields little-endian). Fixed, so builds are reproducible.
    const ESP_TYPE: [u8; 16] = [
        0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9,
        0x3b,
    ];
    // "Linux file system data": `fs` mounts the first such partition at `/`.
    const LINUX_TYPE: [u8; 16] = [
        0xaf, 0x3d, 0xc6, 0x0f, 0x83, 0x84, 0x72, 0x47, 0x8e, 0x79, 0x3d, 0x69, 0xd8, 0x47, 0x7d,
        0xe4,
    ];
    const DISK_ID: [u8; 16] = *b"sel4-os-disk-id!";
    const PART_IDS: [[u8; 16]; 2] = [*b"sel4-os-esp-id!!", *b"seos-system-id!!"];
    const NAMES: [&str; 2] = ["EFI", "seOS"];
    let mut disk = vec![0u8; (sectors * 512) as usize];

    let mbr = &mut disk[446..512];
    mbr[4] = 0xee; // protective partition covering the whole disk
    mbr[8..12].copy_from_slice(&1u32.to_le_bytes());
    mbr[12..16].copy_from_slice(&((sectors - 1).min(u32::MAX as u64) as u32).to_le_bytes());
    mbr[64..66].copy_from_slice(&[0x55, 0xaa]);

    let mut entries = vec![0u8; 128 * 128];
    for (k, &(first, last)) in parts.iter().enumerate().take(2) {
        let e = &mut entries[k * 128..(k + 1) * 128];
        e[0..16].copy_from_slice(if k == 0 { &ESP_TYPE } else { &LINUX_TYPE });
        e[16..32].copy_from_slice(&PART_IDS[k]);
        e[32..40].copy_from_slice(&first.to_le_bytes());
        e[40..48].copy_from_slice(&last.to_le_bytes());
        for (i, c) in NAMES[k].encode_utf16().enumerate() {
            e[56 + 2 * i..58 + 2 * i].copy_from_slice(&c.to_le_bytes());
        }
    }
    let entries_crc = crc32(&entries);

    let header = |at: u64, other: u64, table: u64| {
        let mut h = [0u8; 92];
        h[0..8].copy_from_slice(b"EFI PART");
        h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        h[12..16].copy_from_slice(&92u32.to_le_bytes());
        h[24..32].copy_from_slice(&at.to_le_bytes());
        h[32..40].copy_from_slice(&other.to_le_bytes());
        h[40..48].copy_from_slice(&34u64.to_le_bytes());
        h[48..56].copy_from_slice(&(sectors - 34).to_le_bytes());
        h[56..72].copy_from_slice(&DISK_ID);
        h[72..80].copy_from_slice(&table.to_le_bytes());
        h[80..84].copy_from_slice(&128u32.to_le_bytes());
        h[84..88].copy_from_slice(&128u32.to_le_bytes());
        h[88..92].copy_from_slice(&entries_crc.to_le_bytes());
        let crc = crc32(&h);
        h[16..20].copy_from_slice(&crc.to_le_bytes());
        h
    };
    let mut put = |lba: u64, bytes: &[u8]| {
        let at = (lba * 512) as usize;
        disk[at..at + bytes.len()].copy_from_slice(bytes);
    };
    put(1, &header(1, sectors - 1, 2));
    put(2, &entries);
    put(sectors - 33, &entries);
    put(sectors - 1, &header(sectors - 1, 1, sectors - 33));
    disk
}

/// The system partition (ext2): sectors `first..=last` of the disk.
fn system_partition() -> (u64, u64) {
    (ESP_FIRST + ESP_SECTORS, disk_sectors() - 34)
}

/// A disk image (ADR-21): GPT with an EFI system partition (FAT32, holding
/// \EFI\BOOT\BOOTAA64.EFI when `efi` is given) and the system partition (ext2 made by mke2fs
/// from a small tree: /etc/fs, /home, /tmp).
fn disk_image(path: &Path, efi: Option<&Path>) -> Result {
    for (t, hint) in [
        ("mformat", "brew install mtools"),
        ("mke2fs", "brew install e2fsprogs"),
    ] {
        if !has_tool(t) {
            return Err(format!("{t} is required ({hint})"));
        }
    }
    let sectors = disk_sectors();
    let (sys_first, sys_last) = system_partition();
    if sys_last <= sys_first + 2048 {
        return Err(format!("--disk-mib {} is too small", sectors >> 11));
    }
    let esp_last = sys_first - 1;
    let dir = path.parent().unwrap().to_path_buf();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    // The system partition: mke2fs into its own file, then copied into place.
    let tree = dir.join("rootfs");
    let _ = fs::remove_dir_all(&tree);
    for d in ["bin", "etc", "home", "tmp"] {
        fs::create_dir_all(tree.join(d)).map_err(|e| e.to_string())?;
    }
    let write = |p: &str, data: &[u8]| fs::write(tree.join(p), data).map_err(|e| e.to_string());
    write(
        "etc/fs",
        b"# Block cache size of fs, in KiB (at most 2024).\ncache_kib=2048\n",
    )?;
    write(
        "etc/shrc",
        b"# Run by the shell when it starts, one command per line.\nexport EDITOR=edit\n",
    )?;
    install_programs(&tree)?;
    install_accounts(&tree)?;
    let part = dir.join("system.img");
    let _ = fs::remove_file(&part);
    let kib = (sys_last + 1 - sys_first) / 2; // 512-byte sectors
    sh(tool("mke2fs")
        .args([
            "-q",
            "-t",
            "ext2",
            "-b",
            "4096",
            "-O",
            "^dir_index",
            "-L",
            "seOS",
            "-F",
            "-d",
        ])
        .arg(&tree)
        .arg(&part)
        .arg(format!("{kib}k")))?;
    set_owners(&tree, &part)?;
    let mut disk = gpt(sectors, &[(ESP_FIRST, esp_last), (sys_first, sys_last)]);
    let system = fs::read(&part).map_err(|e| e.to_string())?;
    let at = (sys_first * 512) as usize;
    disk[at..at + system.len()].copy_from_slice(&system);
    fs::write(path, disk).map_err(|e| e.to_string())?;
    let esp = format!("{}@@{}", path.display(), ESP_FIRST * 512);
    let mtools = |t: &str, args: &[&str]| sh(Command::new(t).arg("-i").arg(&esp).args(args));
    let size = (esp_last - ESP_FIRST + 1).to_string();
    let hidden = ESP_FIRST.to_string();
    mtools(
        "mformat",
        &[
            "-F", "-v", "SEL4", "-T", &size, "-H", &hidden, "-h", "1", "-s", "63", "::",
        ],
    )?;
    if let Some(efi) = efi {
        mtools("mmd", &["::/EFI", "::/EFI/BOOT"])?;
        mtools(
            "mcopy",
            &[&efi.display().to_string(), "::/EFI/BOOT/BOOTAA64.EFI"],
        )?;
    }
    Ok(())
}

/// Demo commands installed as `#!/bin/demo` stubs (the others are self-test programs).
const DEMO_COMMANDS: &[&str] = &[
    "hello", "exit", "counter", "spin", "crash", "greet", "typing", "parent", "wx", "hog",
];
/// Measurement commands installed as `#!/bin/bench` stubs.
const BENCH_COMMANDS: &[&str] = &[
    "fsbench",
    "fscrash",
    "mkbig",
    "netbench",
    "netcrash",
    "pipebench",
    "sectest",
];

/// `/bin`: `core` and a `#!/bin/core` stub per command of apps/coreutils/commands.txt,
/// the shell, `demo` with its stubs; `/home/sample`, a program to install by copying it.
fn install_programs(tree: &Path) -> Result {
    let copy = |elf: &str, to: &str| {
        fs::copy(app_elf(elf), tree.join(to))
            .map(drop)
            .map_err(|e| format!("{}: {e}", app_elf(elf).display()))
    };
    copy("coreutils", "bin/core")?;
    copy("shell", "bin/shell")?;
    copy("demo", "bin/demo")?;
    copy("bench", "bin/bench")?;
    copy("sample", "home/sample")?;
    copy("login", "bin/login")?;
    fs::create_dir_all(tree.join("sbin")).map_err(|e| e.to_string())?;
    copy("net", "sbin/net")?;
    let commands = fs::read_to_string(root().join("apps/coreutils/commands.txt"))
        .map_err(|e| e.to_string())?;
    let core = commands
        .lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split('\t').next())
        .filter(|n| !n.is_empty())
        .map(|n| (n, "core"));
    let others = DEMO_COMMANDS
        .iter()
        .map(|&n| (n, "demo"))
        .chain(BENCH_COMMANDS.iter().map(|&n| (n, "bench")))
        .chain(["sudo", "passwd", "useradd", "userdel"].map(|n| (n, "login")));
    for (name, target) in core.chain(others) {
        fs::write(tree.join("bin").join(name), format!("#!/bin/{target}\n"))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// The demo accounts (passwords in docs/user-guide/accounts.md, to be changed at the
/// first login): name, uid, gid, home, password.
const ACCOUNTS: &[(&str, u32, u32, &str, &str)] = &[
    ("root", 0, 0, "/root", "root"),
    ("alice", 1000, 100, "/home/alice", "alice"),
    ("bob", 1001, 100, "/home/bob", "bob"),
];

/// `/etc/users` (Argon2id hashes with random salts, the cost `login` uses), `/etc/names`,
/// `/etc/groups` (`admin` may use sudo) and the home directories.
fn install_accounts(tree: &Path) -> Result {
    let mut users = String::from("# name:uid:gid:home:argon2id$m=KiB,t=passes$salt$hash:flags\n");
    let mut names = String::from("# name:uid:gid:home (readable by everyone; see /etc/users)\n");
    let hex = |b: &[u8]| -> String { b.iter().map(|x| format!("{x:02x}")).collect() };
    let mut urandom = fs::File::open("/dev/urandom").map_err(|e| e.to_string())?;
    for &(name, uid, gid, home, password) in ACCOUNTS {
        let mut salt = [0u8; 16];
        urandom.read_exact(&mut salt).map_err(|e| e.to_string())?;
        let params = argon2::Params::new(8192, 3, 1, Some(32)).map_err(|e| e.to_string())?;
        let a = argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params);
        let mut out = [0u8; 32];
        a.hash_password_into(password.as_bytes(), &salt, &mut out)
            .map_err(|e| e.to_string())?;
        users.push_str(&format!(
            "{name}:{uid}:{gid}:{home}:argon2id$m=8192,t=3${}${}:change\n",
            hex(&salt),
            hex(&out)
        ));
        names.push_str(&format!("{name}:{uid}:{gid}:{home}\n"));
        fs::create_dir_all(tree.join(home.trim_start_matches('/'))).map_err(|e| e.to_string())?;
    }
    let write = |p: &str, data: &str| fs::write(tree.join(p), data).map_err(|e| e.to_string());
    write("etc/users", &users)?;
    write("etc/names", &names)?;
    write(
        "etc/groups",
        "# name:gid:members\nroot:0:\nadmin:10:alice\nusers:100:alice,bob\n",
    )?;
    for d in ["var/log", "var/lib", "var/www"] {
        fs::create_dir_all(tree.join(d)).map_err(|e| e.to_string())?;
    }
    // The first boot's seed (devices mixes it with its own entropy; fs replaces it every boot).
    let mut seed = [0u8; 32];
    urandom.read_exact(&mut seed).map_err(|e| e.to_string())?;
    fs::write(tree.join("var/lib/random-seed"), seed).map_err(|e| e.to_string())?;
    // M1 step 8: a private file of bob's that alice tries to read.
    fs::write(tree.join("home/bob/notes.txt"), "bob's private notes\n")
        .map_err(|e| e.to_string())?;
    fs::write(
        tree.join("var/www/index.html"),
        "<!doctype html>\n<title>seOS</title>\n<h1>Hello from seOS</h1>\n<p>Served by httpd on seL4.</p>\n",
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Owners and permissions in the system partition (`mke2fs -d` copies the host's): everything
/// root's, `/etc/users` and `/root` private, homes their users', `/tmp` for everyone.
fn set_owners(tree: &Path, part: &Path) -> Result {
    let mut script = String::new();
    let mut stack = vec![tree.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for e in fs::read_dir(&dir).map_err(|e| e.to_string())?.flatten() {
            let path = e.path();
            let rel = format!("/{}", path.strip_prefix(tree).unwrap().display());
            let is_dir = path.is_dir();
            let mode = match rel.as_str() {
                "/etc/users" | "/var/lib/random-seed" | "/home/bob/notes.txt" => 0o100600,
                // The network service's image: init starts it, nobody else needs it.
                "/sbin/net" => 0o100700,
                "/root" => 0o40700,
                "/tmp" => 0o41777,
                _ if is_dir => 0o40755,
                _ if rel.starts_with("/bin/") || rel == "/home/sample" => 0o100755,
                _ => 0o100644,
            };
            let (uid, gid) = ACCOUNTS
                .iter()
                .find(|a| rel == a.3 || rel.starts_with(&format!("{}/", a.3)))
                .map_or((0, 0), |a| (a.1, a.2));
            script.push_str(&format!(
                "sif {rel} uid {uid}\nsif {rel} gid {gid}\nsif {rel} mode 0{mode:o}\n"
            ));
            if is_dir {
                stack.push(path);
            }
        }
    }
    script.push_str("sif / uid 0\nsif / gid 0\nsif / mode 040755\n");
    let file = part.with_extension("owners");
    fs::write(&file, script).map_err(|e| e.to_string())?;
    let out = tool("debugfs")
        .arg("-w")
        .arg("-f")
        .arg(&file)
        .arg(part)
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!("debugfs: {}", String::from_utf8_lossy(&out.stderr)));
    }
    Ok(())
}

/// Checks the system partition of a raw disk image with the host's e2fsprogs: `e2fsck` finds no
/// error, and `debugfs` reads `path` from it. Returns that file's contents.
fn host_check(disk: &Path, path: &str) -> Result<String> {
    let (first, last) = system_partition();
    let raw = fs::read(disk).map_err(|e| format!("{}: {e}", disk.display()))?;
    let part = disk.with_extension("check.img");
    fs::write(
        &part,
        &raw[(first * 512) as usize..((last + 1) * 512) as usize],
    )
    .map_err(|e| e.to_string())?;
    let fsck = tool("e2fsck")
        .arg("-fn")
        .arg(&part)
        .output()
        .map_err(|e| e.to_string())?;
    if !fsck.status.success() {
        return Err(format!(
            "e2fsck found errors on {}:\n{}",
            disk.display(),
            String::from_utf8_lossy(&fsck.stdout)
        ));
    }
    let cat = tool("debugfs")
        .args(["-R", &format!("cat {path}")])
        .arg(&part)
        .output()
        .map_err(|e| e.to_string())?;
    let _ = fs::remove_file(&part);
    Ok(String::from_utf8_lossy(&cat.stdout).into_owned())
}

/// VirtualBox boot disk: the disk image with the EFI loader built for VirtualBox's DTS.
fn image(release: bool, selftest: bool) -> Result<PathBuf> {
    let loader = build(Platform::Vbox, release, selftest)?;
    let dir = root().join("target/vbox");
    let efi = dir.join("BOOTAA64.EFI");
    sh(Command::new(format!("{}objcopy", cross_prefix()?))
        .args(["-O", "binary"])
        .arg(&loader)
        .arg(&efi))?;
    let disk = dir.join("disk.img");
    disk_image(&disk, Some(&efi))?;
    Ok(disk)
}

fn vbox(args: &[&str]) -> Result {
    sh(Command::new("VBoxManage").args(args).stdout(Stdio::null()))
}

/// Best-effort VBoxManage call (cleanup that may have nothing to do): no output, result ignored.
fn vbox_quiet(args: &[&str]) {
    let _ = Command::new("VBoxManage")
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Creates the VirtualBox VM with the README section 6 device set. kernel/vbox-arm.dts was
/// dumped from exactly this configuration: change both together (ADR-16).
fn vbox_create() -> Result {
    vbox(&[
        "createvm",
        "--name",
        VM,
        "--platform-architecture=arm",
        "--ostype",
        "Other_arm64",
        "--register",
    ])?;
    vbox(&[
        "modifyvm",
        VM,
        "--chipset=armv8virtual",
        "--firmware=efi",
        "--memory=1024",
        "--cpus=1",
        "--graphicscontroller=qemuramfb",
        "--vram=16",
        "--nic1=nat",
        "--nic-type1=virtio",
        "--natpf1=http,tcp,,8080,,80",
        "--usb-xhci=on",
        "--mouse=usbtablet",
        "--keyboard=usb",
        "--audio-enabled=off",
        "--uart1=0x3f8",
        "4",
        "--uart-mode1=tcpserver",
        VBOX_SERIAL_PORT,
    ])?;
    vbox(&[
        "storagectl",
        VM,
        "--name",
        "NVMe",
        "--add",
        "pcie",
        "--controller",
        "NVMe",
        "--portcount",
        "1",
    ])?;
    println!("created VM {VM}; serial console on tcp://127.0.0.1:{VBOX_SERIAL_PORT}");
    Ok(())
}

/// A field of `VBoxManage showvminfo --machinereadable` (`None` if the VM does not exist).
fn vm_info(key: &str) -> Option<String> {
    let out = Command::new("VBoxManage")
        .args(["showvminfo", VM, "--machinereadable"])
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let prefix = format!("{key}=");
    text.lines()
        .find_map(|l| l.strip_prefix(&prefix))
        .map(|v| v.trim_matches('"').to_owned())
}

/// Rebuilds the disk, (re)attaches it as the VM's NVMe disk and starts the VM.
fn vbox_run(release: bool, kind: Option<&str>, selftest: bool) -> Result {
    let disk = image(release, selftest)?;
    match vm_info("VMState").as_deref() {
        None => vbox_create()?,
        // Swapping the disk of a running, paused or saved VM would destroy its state.
        Some("poweroff" | "aborted") => {}
        Some(state) => {
            return Err(format!(
                "VM {VM} is {state}; stop it first: VBoxManage controlvm {VM} poweroff"
            ));
        }
    }
    let vdi = disk.with_extension("vdi");
    let vdi_s = vdi.display().to_string();
    let slot = [
        "storageattach",
        VM,
        "--storagectl",
        "NVMe",
        "--port",
        "0",
        "--device",
        "0",
    ];
    vbox_quiet(&[&slot[..], &["--medium", "none"]].concat());
    vbox_quiet(&["closemedium", "disk", &vdi_s, "--delete"]);
    let _ = fs::remove_file(&vdi);
    vbox(&[
        "convertfromraw",
        &disk.display().to_string(),
        &vdi_s,
        "--format",
        "VDI",
    ])?;
    vbox(&[&slot[..], &["--type", "hdd", "--medium", &vdi_s]].concat())?;
    // VMs made wrote their serial port to a file; console input needs TCP.
    vbox(&[
        "modifyvm",
        VM,
        "--uart-mode1",
        "tcpserver",
        VBOX_SERIAL_PORT,
    ])?;
    // VMs made have no port forwarding for httpd (host 8080 -> guest 80).
    vbox_quiet(&["modifyvm", VM, "--natpf1", "delete", "http"]);
    vbox(&["modifyvm", VM, "--natpf1", "http,tcp,,8080,,80"])?;
    vbox(&["startvm", VM, "--type", kind.unwrap_or("gui")])?;
    println!("serial console: nc 127.0.0.1 {VBOX_SERIAL_PORT}");
    Ok(())
}

/// Boots the VM headless and runs the boot test and the demo over its serial port, with
/// console input (the VirtualBox check), then the power button test. The output goes
/// to logs/ (`log_dir`).
fn vbox_test() -> Result {
    host_server()?;
    let start = Instant::now();
    let (typed, junk) = (typed_input(), junk_input());
    let log = vbox_session("vbox-demo", Some(true), &demo_steps(&typed, &junk))?;
    for (k, v) in metrics(&log) {
        println!("{k}={v}");
    }
    println!("vbox test: PASS ({:.1}s)", start.elapsed().as_secs_f64());
    // The VM's disk, converted back to raw, holds the demo's file and passes the host's fsck.
    let raw = root().join("target/vbox/disk-after.img");
    let _ = fs::remove_file(&raw);
    let vdi = root().join("target/vbox/disk.vdi");
    vbox(&[
        "clonemedium",
        "disk",
        &vdi.display().to_string(),
        &raw.display().to_string(),
        "--format",
        "RAW",
    ])?;
    let note = host_check(&raw, "/docs/note.txt");
    vbox_quiet(&["closemedium", "disk", &raw.display().to_string()]);
    let note = note?;
    if note != "xin chao\n" {
        return Err(format!("/docs/note.txt on the VM's disk holds {note:?}"));
    }
    println!("disk check on the host: PASS (e2fsck clean, /docs/note.txt read back)");
    let press = || vbox(&["controlvm", VM, "acpipowerbutton"]);
    vbox_session("vbox-power-button", None, &power_button_steps(&press))?;
    println!("power button test: PASS");
    Ok(())
}

/// Starts the VM headless (rebuilding its disk when `rebuild`) and runs `steps` on its serial
/// port. The VM is powered off afterwards in any case.
/// `rebuild`: `Some(selftest)` makes a fresh disk first (a test build or not); `None` boots the
/// disk as it is.
fn vbox_session(log: &str, rebuild: Option<bool>, steps: &[Step]) -> Result<String> {
    if let Some(selftest) = rebuild {
        vbox_run(false, Some("headless"), selftest)?;
    } else {
        vbox(&["startvm", VM, "--type", "headless"])?;
    }
    let booted = Instant::now();
    let addr = format!("127.0.0.1:{VBOX_SERIAL_PORT}");
    let console = loop {
        match std::net::TcpStream::connect(&addr) {
            Ok(c) => break Ok(c),
            Err(_) if booted.elapsed() < Duration::from_secs(30) => {
                thread::sleep(Duration::from_millis(200))
            }
            Err(e) => break Err(format!("VM serial port {addr}: {e}")),
        }
    };
    let result = console.and_then(|mut input| {
        let output = input.try_clone().map_err(|e| e.to_string())?;
        // VirtualBox stops the VM on an emulation assertion; say so instead of waiting it out.
        let mut alive = || match vm_info("VMState").filter(|s| s != "running") {
            Some(state) => {
                let logs = vm_info("LogFldr").unwrap_or_default();
                Err(format!("VM stopped ({state}); see {logs}/VBox.log"))
            }
            None => Ok(()),
        };
        drive(log, output, &mut input, steps, &mut alive)
    });
    vbox_quiet(&["controlvm", VM, "poweroff"]);
    // The next start fails while the VM is still shutting down.
    while vm_info("VMState").is_some_and(|s| s != "poweroff" && s != "aborted") {
        thread::sleep(Duration::from_millis(200));
    }
    result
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

    #[test]
    fn crc32_check_value() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    }

    #[test]
    fn gpt_headers_are_consistent() {
        let sectors = 4096;
        let disk = gpt(sectors, &[(2048, 3000), (3001, sectors - 34)]);
        assert_eq!(&disk[510..512], &[0x55, 0xaa]);
        for (lba, table) in [(1, 2), (sectors - 1, sectors - 33)] {
            let at = (lba * 512) as usize;
            let mut h = disk[at..at + 92].to_vec();
            assert_eq!(&h[0..8], b"EFI PART");
            let crc = u32::from_le_bytes(h[16..20].try_into().unwrap());
            h[16..20].fill(0);
            assert_eq!(crc32(&h), crc, "header CRC at LBA {lba}");
            assert_eq!(u64::from_le_bytes(h[72..80].try_into().unwrap()), table);
            let entries = &disk[(table * 512) as usize..(table * 512) as usize + 128 * 128];
            assert_eq!(
                crc32(entries),
                u32::from_le_bytes(h[88..92].try_into().unwrap())
            );
            assert_eq!(
                u64::from_le_bytes(entries[32..40].try_into().unwrap()),
                2048
            );
            assert_eq!(
                u64::from_le_bytes(entries[128 + 32..128 + 40].try_into().unwrap()),
                3001
            );
        }
    }
}
