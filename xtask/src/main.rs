//! Build, run, test and measure the OS. The only build entry point (ADR-15).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::{OnceLock, mpsc};

static DISK_SIZE_MIB: OnceLock<u64> = OnceLock::new();
/// QEMU's disk is an SD card behind an SD host controller, not NVMe.
static SD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// ADR-60: what QEMU does when the watchdog runs out: reset (the default), or
/// pause for the long runs, whose hang capture needs the machine as it stopped.
static WATCHDOG_PAUSE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// `--iommu`: QEMU's `virt` with an SMMUv3 in front of the PCIe devices.
static IOMMU: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// QEMU takes only SD cards whose size is a power of two.
const SD_DISK_MIB: u64 = 512;

fn sd() -> bool {
    SD.load(Ordering::Relaxed)
}
/// `release`: the disk is the same on every build from the same sources.
static REPRODUCIBLE: OnceLock<bool> = OnceLock::new();
const VERSION: &str = "0.6.0";
/// Every file time in a release disk: 2026-11-17 00:00 UTC.
const RELEASE_EPOCH: u64 = 1_794_873_600;

fn reproducible() -> bool {
    REPRODUCIBLE.get().copied().unwrap_or(false)
}

/// Bytes a release build takes from `what` instead of the random device: the same every build.
fn fixed_bytes(what: &str, out: &mut [u8]) {
    use sha2::{Digest, Sha256};
    let d = Sha256::digest(format!("seOS {VERSION} {what}").as_bytes());
    out.copy_from_slice(&d[..out.len()]);
}

fn disk_sectors() -> u64 {
    DISK_SIZE_MIB.get().copied().unwrap_or(DISK_MIB) << 11
}
use std::time::{Duration, Instant};
use std::{env, fs, thread};

mod aotc;
mod fuzzeng;
mod spec;
mod wasi;
mod workloads;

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
/// The QEMU memory size the next build and boot use. The kernel takes RAM from the device tree
/// (ADR-16), so another size gets its own dump and kernel build (`mem_suffix`).
static QEMU_MIB: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(QEMU_MEM_MIB);

/// "" for the usual QEMU memory size, else "-<n>m" (build folders apart).
fn mem_suffix() -> String {
    match QEMU_MIB.load(Ordering::Relaxed) {
        QEMU_MEM_MIB => String::new(),
        mib => format!("-{mib}m"),
    }
}
const BOOT_TIMEOUT: Duration = Duration::from_secs(120);
/// The whole demo session of `test` and `vbox-test` (about 2 minutes). It was
/// BOOT_TIMEOUT, whose SFTP steps pushed the session past 120 s: each run then
/// "timed out" wherever it happened to be, which looked like a lost console.
/// 900 s (was 600): the ten-module and crash steps add about 2.5 minutes.
const DEMO_TIMEOUT: Duration = Duration::from_secs(900);
/// `--headless`: init built without screen and USB, and a disk without the desktop.
static HEADLESS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn headless() -> bool {
    HEADLESS.load(Ordering::Relaxed)
}

/// ADR-42: the tests' modules run on `/bin/aot` (each test disk module has its
/// signed `.aot`); `run_cmd` is how they start.
static AOT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn run_cmd() -> &'static str {
    if AOT.load(Ordering::Relaxed) {
        "run --engine aot"
    } else {
        "run"
    }
}

fn engine_label() -> &'static str {
    if AOT.load(Ordering::Relaxed) {
        "aot"
    } else {
        "wasmi"
    }
}

/// a session whose console stays silent this long (s) while waiting fails at once,
/// with `ps` taken over ssh (0: never). `chaos` sets it once soak runs.
static QUIET_SECS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// How long one console session may take; `stress` raises it.
static SESSION_SECS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(BOOT_TIMEOUT.as_secs());
const VM: &str = "seOS";
/// The VM's UART 1 is a TCP server on this host port: xtask reads output and sends input.
const VBOX_SERIAL_PORT: &str = "6001";
/// Default disk size (`--disk-mib` changes it): a 64 MiB EFI partition, the rest ext2.
// 320 (was 160): test disks carry every test module compiled for /bin/aot too
// (about 70 MB: compiled code is about six times its `.wasm`). Release disks set 256.
/// ADR-62: two system slots, and the data partition with the test suites
/// (`/usr/local/share/wasm-tests`, about 110 MB).
const DISK_MIB: u64 = 448;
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
    ("net_tcp_fw_mbps", 20),
    // TCP at most 5 % slower with 50 firewall rules.
    ("net_fw_slowdown_pct", 5),
    // TCP connect and TLS handshake to the test host; an HTTPS download.
    ("tls_connect_us", 100_000),
    // TCP at most 30 % slower with a simple packet-filter plugin (compiled).
    ("net_plugin_slowdown_aot_pct", 30),
    ("https_mbps", 20),
    // it: a packet to `poll` returning; TCP through loopback.
    ("poll_wake_us", 100),
    ("loopback_mbps", 100),
    // it: the whole screen drawn at 60 frames a second; USB interrupt to the screen
    // updated (the pointer; a typed key echoed by the shell) within a frame.
    ("screen_redraw_us", 16_666),
    ("usb_pointer_to_screen_us", 16_000),
    ("usb_key_to_screen_us", 16_000),
    // a click in the menu to the application's first frame on screen.
    ("app_open_us", 200_000),
    // `run hello.wasm` from Enter to the prompt again (process, load, run).
    ("wasm_start_us", 20_000),
    // a module on /bin/aot at most 2.5 times native code's time. Always
    // with fuel there (the CPU limit), so the 1.5 asked for without fuel has no case to measure.
    ("aot_cpu_ratio_sha256_pct", 250),
    ("aot_cpu_ratio_json_pct", 250),
    ("aot_cpu_ratio_lz_pct", 250),
    ("aot_cpu_ratio_coremark_pct", 250),
];

/// MVP budgets from the project plan.
const BUDGETS: &[(&str, u64)] = &[
    // "Each app or multi-call binary ≤ 512 KB", for the root task too: `init`'s own code, and
    // each server it carries (the bundle itself is no single binary; the whole boot
    // image has its own budget).
    ("init_bytes", 512 << 10),
    ("ui_bytes", 512 << 10),
    ("fs_bytes", 512 << 10),
    ("devices_bytes", 512 << 10),
    // the USB host, out of `ui`.
    ("usb_bytes", 512 << 10),
    // ADR-51: the DMA guard.
    ("dmaguard_bytes", 512 << 10),
    ("image_bytes", 32 << 20),
    // RAM used once booted, idle at the login screen: 16 MB in text mode (M1); 24 MB with the
    // graphical screen.
    ("ram_used_bytes", 24 << 20),
    // earlier target for the root task after its self-test: 2 MiB; 2.5 MiB
    //, whose root CNode of 32,768 CSlots takes 1 MiB of kernel memory; 3 MiB
    // from `blk`, `usb` and their shared pages left 24 KiB.
    ("init_ram_bytes", 3 << 20),
    // the shell (release, stripped).
    ("shell_bytes", 256 << 10),
    // /bin/core, and everything in /bin.
    ("core_bytes", 512 << 10),
    // a program with TLS may be 1 MB, as a server (ADR-29).
    ("fetch_bytes", 1 << 20),
    ("httpd_bytes", 1 << 20),
    // sshd, with its own cryptography (RustCrypto).
    ("sshd_bytes", 1 << 20),
    // /bin/aot, Wasmtime and WASI; 4 MiB (24/11/2026:
    // the component model and WASI Preview 2).
    ("aot_bytes", 4 << 20),
    // /bin may be 4 MiB (programs with crypto); 5 MiB from
    // /bin/aot, the second WebAssembly engine; 8 MiB
    //: room for /bin/aot's 4 MiB.
    ("bin_bytes", 8 << 20),
    // the headless build idle with sshd and a shell: 12 MB (stretch 8);
    // sshd listening within 1 s of the machine starting (init's self-tests left out).
    // ADR-54: 13 MiB, was 12; the
    // eleventh process takes about 0.8 MB (its CNode, image, stack, heap).
    ("ram_headless_bytes", 13 << 20),
    ("sshd_ready_us", 1_000_000),
    // no limit on lines (0: measured and reported only); 32 dependencies.
    ("rust_loc", 0),
    // reported each time. a gate at 4,000 after
    // sysinit took the servers' start and devices (ADR-54); the plan's 2,500 was not reached.
    ("root_task_loc", 4_000),
    ("tcb_loc", 0),
    ("deps", 32),
    // M1: the system's size on the disk.
    ("system_disk_bytes", 16 << 20),
];

#[derive(Clone, Copy, PartialEq)]
enum Platform {
    /// QEMU `virt` with the DTB QEMU dumps; booted directly with `-kernel`.
    Qemu,
    /// VirtualBox ARMv8Virtual with kernel/vbox-arm.dts; booted by UEFI from disk (ADR-16).
    Vbox,
    /// QEMU `virt` like `Qemu`, but booted like VirtualBox: edk2 runs the EFI elfloader from
    /// the disk's EFI partition (earlier/05 carried item).
    QemuEfi,
}

impl Platform {
    fn name(self) -> &'static str {
        match self {
            Platform::Qemu => "qemu",
            Platform::Vbox => "vbox",
            Platform::QemuEfi => "qemu-efi",
        }
    }
}

#[derive(Clone, Copy)]
enum Step<'a> {
    Expect(&'a str),
    Send(&'a str),
    /// Runs a host command (e.g. presses the VM's power button).
    Do(&'a dyn Fn() -> Result),
    /// Waits for the machine to power off: the console closes or `alive` fails.
    Off,
    /// a command that needs the Internet, and the text that shows it worked. If that
    /// text is not there within a minute and the Mac itself was offline meanwhile (its network
    /// dropped for 30-60 s every few minutes, `host_probe`), the command is sent again once the
    /// Mac is back, up to three times. If the Mac stayed online, it fails as `Expect` would.
    Online(&'a str, &'a str),
    /// types the text one key at a time, each once the last is echoed; fails if a
    /// key takes longer than the limit (µs) to come back. Prints `METRIC key_echo_us=` (the
    /// slowest, timed on the host: the serial line and QEMU or VirtualBox included).
    Echo(&'a str, u64),
    /// after `ping`, its replies up to the `round trip` line: fails if their median
    /// is over the limit (µs). the median, not the slowest, which a busy Mac's own
    /// delays decide (diagnosis: QEMU's user network and waking the vCPU, with or
    /// without the load). A broken CPU limit makes most replies slow, and so the median.
    PingMedian(u64),
    /// sends the command until its output has the text (`.1`), every 250 ms for
    /// up to 5 s: a line typed into a Terminal whose shell is still starting runs late.
    Poll(&'a str, &'a str),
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
    HEADLESS.store(flag("--headless"), Ordering::Relaxed);
    IOMMU.store(flag("--iommu"), Ordering::Relaxed);
    if flag("--sd") {
        SD.store(true, Ordering::Relaxed);
        let _ = DISK_SIZE_MIB.set(SD_DISK_MIB);
    }
    let card = if flag("--igb") {
        "igb,netdev=n0,addr=0x6,romfile="
    } else if flag("--e1000e") {
        "e1000e,netdev=n0,addr=0x6,romfile="
    } else {
        "virtio-net-pci,netdev=n0,addr=0x6"
    };
    // ADR-59: a virtio device bypasses QEMU's SMMU unless told otherwise (modern
    // devices only: no legacy interface).
    let card = if IOMMU.load(Ordering::Relaxed) && card.starts_with("virtio") {
        Box::leak(format!("{card},disable-legacy=on,iommu_platform=on").into_boxed_str())
    } else {
        card
    };
    let _ = NIC0.set(card);
    if flag("--assured") {
        ASSURED.store(true, Ordering::Relaxed);
        TCG.store(true, Ordering::Relaxed);
        // With hypervisor support seL4's qemu-arm-virt keeps the first 512 MiB for a guest VM
        // (overlay-reserve-vm-memory.dts): seOS's usual 256 MiB come after it.
        QEMU_MIB.store(ASSURED_MIB, Ordering::Relaxed);
    }
    let platform = match args.iter().skip_while(|a| *a != "--platform").nth(1) {
        Some(p) if p == "vbox" => Ok(Platform::Vbox),
        Some(p) if p == "qemu-efi" => Ok(Platform::QemuEfi),
        Some(p) if p != "qemu" => Err(format!("unknown platform {p:?} (qemu, qemu-efi or vbox)")),
        _ => Ok(Platform::Qemu),
    };
    let result = platform.and_then(|platform| match args.first().map(String::as_str) {
        Some("build") => build(platform, release, false).map(drop),
        // `--selftest`: the test build (init's self-tests at boot; `fscrash` makes fs panic).
        Some("run") if platform == Platform::Vbox => vbox_run(release, None, flag("--selftest")),
        Some("run") if platform == Platform::QemuEfi => image(platform, release, false)
            .and_then(|disk| sh(window(qemu_efi(&disk)).args(["-serial", "mon:stdio"]))),
        // `--fresh`: a new disk first (the old one may hold a /sbin/net from an older build).
        Some("run") => build(platform, release, false).and_then(|loader| {
            if flag("--fresh") || !run_disk().exists() {
                tls_server()?;
                disk_image(&run_disk(), None)?;
            }
            sh(&mut qemu(&loader))
        }),
        Some("test") => test(flag("--verbose")),
        Some("check") => check(),
        Some("budget") => budget(flag("--save")),
        Some("licenses") => licenses(),
        Some("demo-edge") => demo_edge(),
        Some("bench") => bench(
            args.get(1).and_then(|n| n.parse().ok()).unwrap_or(20),
            flag("--save"),
        ),
        Some("release") => make_release(),
        Some("update-bundle") => update_bundle(
            platform,
            args.iter()
                .skip_while(|a| *a != "--key")
                .nth(1)
                .map(String::as_str),
        ),
        Some("soak") => soak(args.get(1).and_then(|n| n.parse().ok()).unwrap_or(60)),
        Some("chaos") => chaos(args.get(1).and_then(|n| n.parse().ok()).unwrap_or(1)),
        Some("chaos-one") => {
            PCAP.store(args.iter().any(|a| a == "--pcap"), Ordering::Relaxed);
            chaos_one(
            args.get(1).map_or("dmaguard", |s| s.as_str()),
            args.get(2).and_then(|n| n.parse().ok()).unwrap_or(30),
            args.get(3).and_then(|n| n.parse().ok()).unwrap_or(20),
            )
        }
        Some("uefi") => {
            SESSION_SECS.store(DEMO_TIMEOUT.as_secs(), Ordering::Relaxed);
            uefi_test()
        }
        Some("timers") => timers(
            args.get(1).and_then(|n| n.parse().ok()).unwrap_or(30),
            args.iter().any(|a| a == "--tcg"),
        ),
        Some("fuzz-ssh") => fuzz_ssh(args.get(1).and_then(|n| n.parse().ok()).unwrap_or(60)),
        Some("fuzz") => fuzz_one(
            args.get(1).map_or("ui", String::as_str),
            args.get(2).and_then(|n| n.parse().ok()).unwrap_or(60),
            args.get(3).and_then(|n| n.parse().ok()).unwrap_or(1),
            args.get(4).map(String::as_str),
        ),
        Some("stress") => stress(args.get(1).and_then(|n| n.parse().ok()).unwrap_or(60)),
        Some("repeat") => match (args.get(1).and_then(|n| n.parse().ok()), args.get(2)) {
            (Some(n), Some(line)) => {
                PCAP.store(flag("--pcap"), Ordering::Relaxed);
                repeat(n, line)
            }
            _ => Err("usage: cargo xtask repeat <n> '<command line>'".into()),
        },
        Some("image") => image(
            // `image` makes the VirtualBox disk unless `--platform qemu-efi` asks for QEMU's.
            if platform == Platform::QemuEfi { platform } else { Platform::Vbox },
            release,
            false,
        ).map(|disk| println!("{}", disk.display())),
        Some("disk") => build_apps()
            .and_then(|()| disk_image(&run_disk(), None))
            .map(|()| println!("{}", run_disk().display())),
        Some("vbox-mine") => vbox_mine(flag("--fresh")),
        Some("vbox-create") => vbox_create(),
        Some("vbox-test") => match args.get(1).filter(|a| a.ends_with(".ova")) {
            Some(ova) => vbox_ova_test(Path::new(ova)),
            None => vbox_test(),
        },
        Some("m1") => m1(platform),
        Some("setup") => setup(),
        // the official WASI tests (vendored from a clone), and a run of them alone.
        Some("wasi-vendor") => match args.get(1) {
            Some(src) => wasi::vendor(Path::new(src)),
            None => Err("usage: cargo xtask wasi-vendor <wasi-testsuite clone, branch prod/testsuite-base>".into()),
        },
        Some("wasi-test") => wasi::quick(),
        Some("spec") => spec::quick(),
        Some("workloads") => workloads::quick(),
        // ADR-42: a module compiled for /bin/aot and signed.
        Some("aot") => aotc::command(&args),
        // random modules on both engines, compared.
        Some("fuzz-engines") => fuzzeng::command_line(
            args.get(1).and_then(|n| n.parse().ok()).unwrap_or(60),
            args.get(2).and_then(|n| n.parse().ok()).unwrap_or(1),
        ),
        Some("clean") => fs::remove_dir_all(root().join("target")).map_err(|e| e.to_string()),
        _ => Err("usage: cargo xtask <setup|build|run|test [--verbose]|check|budget [--save]|bench [runs] [--save]|image|disk|vbox-create|vbox-test|m1|clean> [--platform qemu|vbox] [--release] [--headless] [--disk-mib N]".into()),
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
    apply_patches(src, "kernel/patches")
}

/// The same for seL4_tools (the elfloader): kernel/patches-tools.
fn patch_tools(src: &Path) -> Result {
    apply_patches(src, "kernel/patches-tools")
}

fn apply_patches(src: &Path, dir: &str) -> Result {
    let mut patches: Vec<PathBuf> = fs::read_dir(root().join(dir))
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
    let index = root().join(format!("target/{}-expected.index", dir.replace('/', "-")));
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
    let k = applied.ok_or(format!(
        "{} has changes other than {dir}; delete it to refetch",
        src.display()
    ))?;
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
    patch_tools(&fetch(&SEL4_TOOLS)?)?;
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
    if assured() {
        return assured_dir().join("kernel/install");
    }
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
        root.join("kernel/assured.cmake"),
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
            .arg(kernel_config())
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
    let src = kernel_src()?;
    let prefix = format!("-DCMAKE_INSTALL_PREFIX={}", kernel_install().display());
    cmake_ninja(
        &src,
        &kernel_install().with_file_name("build"),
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
    if assured() {
        cmd.env("CARGO_TARGET_DIR", cargo_target());
    }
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
        .env("NIC_ELF", app_elf("nic"))
        .env("BLK_ELF", app_elf("blk"))
        .env("USB_ELF", app_elf("usb"))
        .env("DMAGUARD_ELF", app_elf("dmaguard"))
        .env("SYSINIT_ELF", app_elf("sysinit"))
        .env("LOGIN_SHA256", digest("login").0)
        .env("LOGIN_LEN", digest("login").1.to_string())
        .env("NET_SHA256", digest("net").0)
        .env("NET_LEN", digest("net").1.to_string())
        .env("SVCMGR_SHA256", digest("svcmgr").0)
        .env("SVCMGR_LEN", digest("svcmgr").1.to_string())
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
        // The release's version, for what programs show (System Info).
        .env("SEOS_VERSION", VERSION)
        // ADR-63: the key `update` trusts.
        .env(
            "SEOS_UPDATE_KEY",
            aotc::update_public_hex().unwrap_or_default(),
        )
        .args([subcommand, "-Zunstable-options", "--target", APP_TARGET])
        .args([
            "-p",
            "demo",
            "-p",
            "desk",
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
            "-p",
            "nic",
            "-p",
            "blk",
            "-p",
            "usb",
            "-p",
            "dmaguard",
            "-p",
            "sysinit",
            "-p",
            "fetch",
            "-p",
            "httpd",
            "-p",
            "svcmgr",
            "-p",
            "sshd",
            "-p",
            "wasm",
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
    cargo_target()
        .join(APP_TARGET)
        .join("release")
        .join(format!("{name}.elf"))
}

fn build_apps() -> Result {
    // Before `cargo_app` uses it: a release without its update key stops here.
    aotc::update_public_hex()?;
    sh(&mut cargo_app("build"))
}

/// `selftest`: `init` runs its self-tests and prints METRIC lines (test, budget, bench).
fn build_init(release: bool, selftest: bool) -> Result<PathBuf> {
    build_apps()?;
    let mut cmd = cargo_sel4("build");
    if release {
        cmd.arg("--release");
    }
    let features: Vec<&str> = [("selftest", selftest), ("headless", headless())]
        .into_iter()
        .filter_map(|(f, on)| on.then_some(f))
        .collect();
    if !features.is_empty() {
        cmd.args(["--features", &features.join(",")]);
    }
    sh(&mut cmd)?;
    let profile = if release { "release" } else { "debug" };
    Ok(cargo_target().join(TARGET).join(profile).join("init.elf"))
}

/// Builds kernel, init and the elfloader image that carries both (ADR-15); returns the image.
fn build(platform: Platform, release: bool, selftest: bool) -> Result<PathBuf> {
    build_libsel4()?;
    let init = build_init(release, selftest)?;
    boot_image(platform, &init)
}

fn boot_image(platform: Platform, init: &Path) -> Result<PathBuf> {
    let root = root();
    patch_tools(&fetch(&SEL4_TOOLS)?)?;
    fetch(&UTIL_LIBS)?;
    let dir = root.join("target").join(format!(
        "{}{}{}",
        platform.name(),
        mem_suffix(),
        if assured() { "-assured" } else { "" }
    ));
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    // A fixed path, so a different init needs no reconfigure. Not fs::copy: on macOS it keeps the
    // source's mtime, and ninja would then miss a switch back to an older init.
    let rootserver = dir.join("rootserver.elf");
    fs::read(init)
        .and_then(|elf| fs::write(&rootserver, elf))
        .map_err(|e| format!("{}: {e}", init.display()))?;
    let mut defs = vec![
        format!("-DROOTSERVER={}", rootserver.display()),
        format!("-DSEL4_DIR={}", kernel_src()?.display()),
    ];
    if platform != Platform::Vbox {
        if !qemu_disk().exists() {
            disk_image(&qemu_disk(), None)?;
        }
        dump_qemu_dtb()?;
        defs.push(format!("-DQEMU_DTB={}", qemu_dtb().display()));
    } else {
        defs.push(format!(
            "-DKernelCustomDTS={}",
            root.join("kernel/vbox-arm.dts").display()
        ));
    }
    if platform != Platform::Qemu {
        defs.push("-DElfloaderImage=efi".into());
    }
    let build = dir.join("boot");
    cmake_ninja(&root.join("kernel"), &build, &defs, "elfloader")?;
    Ok(build.join("elfloader/elfloader"))
}

/// `--assured` (ADR-53): seL4 17.0.0 without its patches, configured as the verified
/// MCS configuration (`kernel/assured.cmake`), at EL2 on QEMU TCG; built apart (`assured_dir`).
/// Must match `QEMU_MEMORY` in kernel/assured.cmake.
const ASSURED_MIB: usize = 768;
static ASSURED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn assured() -> bool {
    ASSURED.load(Ordering::Relaxed)
}

/// Where the assured build keeps everything it builds (`target/assured/`): its own kernel source,
/// kernel, libsel4, cargo target and boot image, so it never rebuilds the usual ones.
fn assured_dir() -> PathBuf {
    root().join("target/assured")
}

/// The kernel source: the pinned checkout with kernel/patches applied, or (assured) the same
/// commit exported without them.
fn kernel_src() -> Result<PathBuf> {
    let src = fetch(&SEL4)?;
    if !assured() {
        patch_kernel(&src)?;
        return Ok(src);
    }
    let clean = assured_dir().join("seL4");
    if !clean.join("CMakeLists.txt").exists() {
        fs::create_dir_all(&clean).map_err(|e| e.to_string())?;
        // HEAD is the pinned commit; the patches are working-tree changes, left out.
        let tar = git(&src)
            .args(["archive", "--format=tar", "HEAD"])
            .output()
            .map_err(|e| e.to_string())?;
        if !tar.status.success() {
            return Err("git archive of kernel/seL4 failed".into());
        }
        let mut untar = Command::new("tar")
            .arg("-x")
            .arg("-C")
            .arg(&clean)
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        use std::io::Write;
        untar
            .stdin
            .take()
            .unwrap()
            .write_all(&tar.stdout)
            .map_err(|e| e.to_string())?;
        if !untar.wait().map_err(|e| e.to_string())?.success() {
            return Err("tar -x of the clean kernel failed".into());
        }
    }
    Ok(clean)
}

/// The kernel configuration `cmake -C` loads.
fn kernel_config() -> PathBuf {
    root().join(if assured() {
        "kernel/assured.cmake"
    } else {
        "kernel/config.cmake"
    })
}

/// cargo's target folder.
fn cargo_target() -> PathBuf {
    if assured() {
        assured_dir().join("cargo")
    } else {
        root().join("target")
    }
}

/// `timers --tcg`: QEMU emulates the CPU, without the host's hypervisor.
static TCG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `--pcap` on `chaos-one`/`timers`: QEMU dumps card 0's frames (`qemu_machine`).
static PCAP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// QEMU's card 0: virtio-net, or `--e1000e` an Intel 82574L, `--igb` an 82576.
static NIC0: std::sync::OnceLock<&str> = std::sync::OnceLock::new();

/// Hardware acceleration for an aarch64 guest on this host, if any.
fn accel() -> Option<&'static str> {
    if TCG.load(Ordering::Relaxed) {
        None
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("hvf")
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64"))
        && Path::new("/dev/kvm").exists()
    {
        Some("kvm")
    } else {
        None
    }
}

/// The disk QEMU attaches as an NVMe drive for `test`, `budget`, `bench`...: each starts from
/// a fresh one.
fn qemu_disk() -> PathBuf {
    root().join("target/qemu/disk.img")
}

/// The USB stick's image: 1 MiB holding byte `i % 251` at offset `i` (`usbtest` reads it).
fn usb_stick() -> PathBuf {
    let path = root().join("target/qemu/usb-stick.img");
    let data: Vec<u8> = (0..1 << 20).map(|i: usize| (i % 251) as u8).collect();
    if fs::read(&path).ok().as_ref() != Some(&data) {
        let _ = fs::create_dir_all(path.parent().unwrap());
        let _ = fs::write(&path, data);
    }
    path
}

/// `run`'s own disk: kept between boots, made when missing; `run --fresh` and
/// `cargo xtask disk` make a new one. Apart from the tests' disk, which they make anew each
/// time: what was saved under `run` stayed only until the next test.
fn run_disk() -> PathBuf {
    root().join("target/qemu/my-disk.img")
}

/// The machine QEMU emulates, with `machine` added to the `-machine` options. The same
/// arguments dump the device tree the kernel is built with (ADR-16): the PCIe layout depends on
/// the accelerator (Hypervisor.framework guests get the low ECAM at 0x3f000000, TCG the high one).
fn qemu_machine(disk: &Path, machine: &str) -> Command {
    let mut cmd = Command::new("qemu-system-aarch64");
    // Assured (ADR-53): the kernel at EL2, as every verified aarch64 configuration.
    let el2 = if assured() { ",virtualization=on" } else { "" };
    let iommu = if IOMMU.load(Ordering::Relaxed) {
        // Stage 2 (ADR-59): dmaguard gives each device its zones, no context descriptors.
        cmd.args(["-global", "arm-smmuv3.stage=2"]);
        ",iommu=smmuv3"
    } else {
        ""
    };
    cmd.args(["-machine", &format!("virt,gic-version=3{el2}{iommu}{machine}")])
        .args(["-m", &format!("{}M", QEMU_MIB.load(Ordering::Relaxed))])
        // the screen, as on VirtualBox (QemuRamFB). No window unless `window` adds
        // one; tests read the screen with `screendump`.
        .args(["-device", "ramfb", "-display", "none"])
        .arg("-drive")
        .arg(format!("file={},if=none,id=d0,format=raw", disk.display()))
        // `--sd`, the same disk as an SD card (SDHC: over 2 GB, SDSC below).
        // Dumping the DTB (no PCI device is in it) may come before the disk is made at a size
        // QEMU takes for an SD card: no card then.
        .args(if sd() && machine.contains("dumpdtb") {
            ["-device", "sdhci-pci,addr=0x2"].as_slice()
        } else if sd() {
            ["-device", "sdhci-pci,addr=0x2", "-device", "sd-card,drive=d0"].as_slice()
        } else {
            ["-device", "nvme,drive=d0,serial=os0,addr=0x2"].as_slice()
        })
        // user-mode networking like VirtualBox's NAT, with the guest's port 80 at
        // the host's 8080. Slot 6 shares slot 2's INTx line, as the NIC and the disk do on
        // VirtualBox, so the shared-interrupt path runs on both targets (ADR-24).
        // Dumping the DTB needs no port (it must not fail while a VM holds 8080).
        .arg("-netdev")
        .arg(if machine.contains("dumpdtb") {
            "user,id=n0"
        } else {
            // UDP 5353 for asking the guest's mDNS responder from the host.
            "user,id=n0,hostfwd=tcp::8080-:80,hostfwd=tcp::8443-:8443,hostfwd=tcp:127.0.0.1:2222-:22,hostfwd=tcp:127.0.0.1:18481-:81,hostfwd=tcp:127.0.0.1:18482-:82,hostfwd=udp:127.0.0.1:15353-:5353"
        })
        // `romfile=`: no iPXE option ROM on the Intel cards (x86 code the firmware cannot run).
        .args(["-device", NIC0.get().copied().unwrap_or("virtio-net-pci,netdev=n0,addr=0x6")]);
    // `--pcap`: card 0's frames, headers only, to `logs/<run>/qemu-n0.pcap`.
    if PCAP.load(Ordering::Relaxed) {
        let file = log_dir().join("qemu-n0.pcap");
        let _ = fs::create_dir_all(log_dir());
        cmd.arg("-object").arg(format!(
            "filter-dump,id=dump0,netdev=n0,file={},maxlen=128",
            file.display()
        ));
    }
    cmd
        // a second card, on virtio-mmio and its own network:
        // eth1, 10.0.3.15, the host at 10.0.3.2; its SSH port at the host's 2223.
        .arg("-netdev")
        .arg(if machine.contains("dumpdtb") {
            "user,id=n1,net=10.0.3.0/24"
        } else {
            "user,id=n1,net=10.0.3.0/24,hostfwd=tcp:127.0.0.1:2223-:22"
        })
        .args(["-device", "virtio-net-device,netdev=n1"])
        // ADR-51: version 2 (not legacy): its queues in separate areas, which
        // dmaguard checks.
        .args(["-global", "virtio-mmio.force-legacy=false"])
        // the host's random generator (`devices` mixes 64 bytes in at start).
        .args([
            "-device",
            if IOMMU.load(Ordering::Relaxed) {
                "virtio-rng-pci,addr=0x4,disable-legacy=on,iommu_platform=on"
            } else {
                "virtio-rng-pci,addr=0x4"
            },
        ])
        // ADR-60: a hardware watchdog (Intel 6300ESB), fed by svcmgr.
        .args(["-device", "i6300esb,addr=0x8"])
        .args([
            "-watchdog-action",
            if WATCHDOG_PAUSE.load(Ordering::Relaxed) {
                "pause"
            } else {
                "reset"
            },
        ])
        // USB keyboard and tablet on an xHCI controller (slot 3: a line of its own).
        .args([
            "-device",
            // 8 USB 2 ports (QEMU's default 4 made it add a hub for the fourth
            // low or full speed device); they come after the 4 USB 3 ones, so the keyboard
            // stays on port 5.
            "qemu-xhci,addr=0x3,p2=8",
            "-device",
            "usb-kbd,id=kbd",
            "-device",
            "usb-tablet",
        ])
        // a USB stick (mass storage, bulk-only SCSI) and a USB network adapter
        // (whose status endpoint never has data: timeouts) for the USB pipes' test
        // (`usbtest`), after the keyboard and tablet so their ports stay the same.
        .arg("-drive")
        .arg(format!(
            "file={},if=none,id=u0,format=raw",
            usb_stick().display()
        ))
        .args(["-device", "usb-storage,drive=u0"])
        .args(["-netdev", "user,id=u1", "-device", "usb-net,netdev=u1"]);
    match accel() {
        Some(accel) => cmd.args(["-accel", accel, "-cpu", "host"]),
        None => cmd.args(["-cpu", "cortex-a72"]),
    };
    cmd
}

fn qemu(loader: &Path) -> Command {
    let mut cmd = qemu_machine(&run_disk(), "");
    cmd.args(["-serial", "mon:stdio", "-kernel"]).arg(loader);
    window(cmd)
}

/// A window showing the screen (`run`); the last `-display` wins.
fn window(mut cmd: Command) -> Command {
    cmd.args(["-display", "cocoa"]);
    cmd
}

/// The test harness's monitor: a TCP port of its own. On the shared console (`mon:stdio`),
/// QEMU stops draining the guest's UART while the monitor has the keyboard, and a guest that
/// prints then waits.
const QEMU_MONITOR: &str = "127.0.0.1:45454";
/// QMP: the only way to send absolute pointer motion (the monitor's `mouse_move` is relative).
const QEMU_QMP: &str = "127.0.0.1:45455";

/// QEMU booting `disk` through UEFI: QEMU's own edk2 build (found in its data directory) runs
/// `\EFI\BOOT\BOOTAA64.EFI`, as VirtualBox's firmware does. The firmware assigns the PCI BARs.
/// `acpi=off`: with firmware and ACPI, QEMU makes an ACPI GED in place of the PL061
/// the built-in device tree describes. `devices` then read nothing there: 0 under
/// Hypervisor.framework, an external abort under TCG (the assured UEFI boot, ADR-53).
fn qemu_efi(disk: &Path) -> Command {
    let mut cmd = qemu_machine(disk, ",acpi=off");
    cmd.args(["-bios", "edk2-aarch64-code.fd"]);
    cmd
}

fn qemu_test(loader: &Path) -> Command {
    let mut cmd = qemu_machine(&qemu_disk(), "");
    cmd.arg("-kernel").arg(loader);
    cmd
}

/// The test harness's console, monitor and QMP on a QEMU command.
fn test_io(mut cmd: Command) -> Command {
    cmd.args(["-serial", "stdio", "-monitor"])
        .arg(format!("tcp:{QEMU_MONITOR},server=on,wait=off"))
        .arg("-qmp")
        .arg(format!("tcp:{QEMU_QMP},server=on,wait=off"));
    cmd
}

/// Sends `events` (QMP `InputEvent`s, a JSON list) to the test QEMU's input devices.
fn qemu_input(events: &str) -> Result {
    qmp(&format!(
        r#"{{"execute":"input-send-event","arguments":{{"events":{events}}}}}"#
    ))
}

/// Runs one QMP command on the QEMU being tested.
fn qmp(command: &str) -> Result {
    use std::io::BufRead;
    let qmp = std::net::TcpStream::connect(QEMU_QMP).map_err(|e| format!("QEMU QMP: {e}"))?;
    qmp.set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| e.to_string())?;
    let mut lines = std::io::BufReader::new(qmp.try_clone().map_err(|e| e.to_string())?).lines();
    let mut out = qmp;
    // Each command answers with a `return` or an `error` line; asynchronous events may come first.
    let mut call = |cmd: String| -> Result {
        writeln!(out, "{cmd}").map_err(|e| e.to_string())?;
        loop {
            let line = lines
                .next()
                .ok_or("QEMU QMP closed")?
                .map_err(|e| format!("QEMU QMP: {e}"))?;
            if line.contains("\"error\"") {
                return Err(format!("QEMU QMP: {line}"));
            }
            if line.contains("\"return\"") {
                return Ok(());
            }
        }
    };
    call(r#"{"execute":"qmp_capabilities"}"#.into())?;
    call(command.into())
}

/// A step that sends QMP input `events` to the test QEMU.
fn input(events: &'static str) -> Step<'static> {
    Step::Do(Box::leak(Box::new(move || qemu_input(events))))
}

/// Runs one command on the monitor of the QEMU being tested.
fn qemu_monitor(command: &str) -> Result {
    qemu_monitor_text(command).map(drop)
}

/// `qemu_monitor`, returning what the command printed.
fn qemu_monitor_text(command: &str) -> Result<String> {
    use std::io::{Read, Write};
    let mut m =
        std::net::TcpStream::connect(QEMU_MONITOR).map_err(|e| format!("QEMU monitor: {e}"))?;
    m.set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| e.to_string())?;
    let mut seen = Vec::new();
    let mut prompt = |m: &mut std::net::TcpStream| -> Result<String> {
        let mut b = [0u8; 256];
        while !String::from_utf8_lossy(&seen).contains("(qemu)") {
            let n = m.read(&mut b).map_err(|e| format!("QEMU monitor: {e}"))?;
            if n == 0 {
                return Err("QEMU monitor closed".into());
            }
            seen.extend_from_slice(&b[..n]);
        }
        let text = String::from_utf8_lossy(&seen).into_owned();
        seen.clear();
        Ok(text)
    };
    prompt(&mut m)?;
    writeln!(m, "{command}").map_err(|e| e.to_string())?;
    prompt(&mut m)
}

/// A step that runs `command` on the test QEMU's monitor.
fn monitor(command: &'static str) -> Step<'static> {
    Step::Do(Box::leak(Box::new(move || qemu_monitor(command))))
}

fn qemu_dtb() -> PathBuf {
    let assured = if assured() { "-assured" } else { "" };
    root().join(format!("target/qemu{}{assured}/qemu.dtb", mem_suffix()))
}

/// Dumps the device tree of the machine `qemu()` runs; rewritten only when it changed, since a
/// new file makes the kernel reconfigure and rebuild.
fn dump_qemu_dtb() -> Result {
    let dtb = qemu_dtb();
    let fresh = dtb.with_extension("dtb.new");
    let _ = fs::create_dir_all(dtb.parent().unwrap());
    sh(qemu_machine(&qemu_disk(), &format!(",dumpdtb={}", fresh.display())).stdout(Stdio::null()))?;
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
    // QEMU's user networking takes the guest's fec0::2 to the host's ::1.
    let listener6 = std::net::TcpListener::bind("[::1]:18081").ok();
    let serve = move |listener: std::net::TcpListener| {
        // A thread per connection, and a read limit: one client that never sends its request
        // must not stall the others.
        for mut conn in listener.incoming().flatten() {
            let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
            std::thread::spawn(move || {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && conn.read(&mut byte).is_ok_and(|n| n == 1) {
                    head.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&head);
                // Every connection and its request line, with the time: evidence for a fetch
                // that times out (VirtualBox, 2 runs in 46).
                if let Ok(mut f) = fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(log_dir().join("host-server.log"))
                {
                    let stamp = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis())
                        .unwrap_or(0);
                    let peer = conn.peer_addr().map(|a| a.to_string()).unwrap_or_default();
                    let line = head.lines().next().unwrap_or("(no request)");
                    let _ = writeln!(f, "{stamp} {peer} {line}");
                }
                // the test CA, for `fetch --cacert`.
                if head.starts_with("GET /ca.pem ") {
                    let pem = fs::read(tls_dir().join("ca.pem")).unwrap_or_default();
                    let _ = write!(
                        conn,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        pem.len()
                    );
                    let _ = conn.write_all(&pem);
                    return;
                }
                let path = head.split_whitespace().nth(1).unwrap_or("");
                let method = head.split_whitespace().next().unwrap_or("");
                // the method, the X-Test header and the body, echoed back.
                if path == "/echo" {
                    let len: usize = http_header(&head, "content-length")
                        .and_then(|l| l.parse().ok())
                        .unwrap_or(0);
                    let mut body = vec![0u8; len.min(1 << 20)];
                    let _ = conn.read_exact(&mut body);
                    let text = format!(
                        "{method} {path} x-test={} {}",
                        http_header(&head, "x-test").unwrap_or("-"),
                        String::from_utf8_lossy(&body)
                    );
                    let _ = write!(
                        conn,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                        text.len()
                    );
                    return;
                }
                // /redirect/N sends to /redirect/N-1, then /redirect/0 to /bytes/10: N+1 redirects.
                if let Some(n) = path
                    .strip_prefix("/redirect/")
                    .and_then(|n| n.parse::<u32>().ok())
                {
                    let to = if n == 0 {
                        "/bytes/10".to_string()
                    } else {
                        format!("/redirect/{}", n - 1)
                    };
                    let _ = write!(
                        conn,
                        "HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    return;
                }
                let n: usize = path
                    .strip_prefix("/bytes/")
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(0);
                // `Range: bytes=K-` (fetch -C -).
                let from: Option<usize> = http_header(&head, "range")
                    .and_then(|r| r.strip_prefix("bytes="))
                    .and_then(|r| r.strip_suffix('-'))
                    .and_then(|k| k.parse().ok());
                let left = match from {
                    Some(k) if k >= n => {
                        let _ = write!(
                            conn,
                            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{n}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        return;
                    }
                    Some(k) => {
                        let _ = write!(
                            conn,
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {k}-{}/{n}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            n - 1,
                            n - k
                        );
                        n - k
                    }
                    None => {
                        let _ = write!(
                            conn,
                            "HTTP/1.1 200 OK\r\nContent-Length: {n}\r\nConnection: close\r\n\r\n"
                        );
                        n
                    }
                };
                let block = vec![b'x'; 64 << 10];
                let mut left = if method == "HEAD" { 0 } else { left };
                while left > 0 {
                    let k = left.min(block.len());
                    if conn.write_all(&block[..k]).is_err() {
                        break;
                    }
                    left -= k;
                }
            });
        }
    };
    if let Some(l6) = listener6 {
        std::thread::spawn(move || serve(l6));
    }
    std::thread::spawn(move || serve(listener));
    // `nc` from the guest: read until the end of data, answer, close.
    let nc = std::net::TcpListener::bind("127.0.0.1:18090")
        .map_err(|e| format!("test nc server on port 18090: {e}"))?;
    std::thread::spawn(move || {
        for mut conn in nc.incoming().flatten() {
            let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
            let mut got = String::new();
            let _ = conn.read_to_string(&mut got);
            let _ = write!(conn, "hello-from-host: {}", got.trim());
        }
    });
    diag_servers()?;
    let _ = STARTED.set(());
    Ok(())
}

/// A header's value in an HTTP request head.
fn http_header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().skip(1).find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

/// how many requests the test proxy has served.
static PROXY_USED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// the guest's capture file, sent with `nc`.
fn pcap_file() -> PathBuf {
    log_dir().join("capture.pcap")
}

/// the earlier host side: an HTTP proxy (18082: `CONNECT` and absolute URLs; the guest's
/// 10.0.2.2 is this host's 127.0.0.1), the netperf reference server (TCP and UDP 15001), and a
/// sink that keeps what `nc` sends to 18091 (the capture file).
fn diag_servers() -> Result {
    use std::io::{Read, Write};
    let bind = |port: u16| {
        std::net::TcpListener::bind(("127.0.0.1", port))
            .map_err(|e| format!("test server on port {port}: {e}"))
    };
    let proxy = bind(18082)?;
    std::thread::spawn(move || {
        for mut conn in proxy.incoming().flatten() {
            std::thread::spawn(move || {
                let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && conn.read(&mut byte).is_ok_and(|n| n == 1) {
                    head.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                let mut words = head.split_whitespace();
                let (method, target) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
                let (authority, rest) = if method == "CONNECT" {
                    (target, String::new())
                } else {
                    let Some(url) = target.strip_prefix("http://") else {
                        let _ = conn.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
                        return;
                    };
                    let (a, path) = url.split_at(url.find('/').unwrap_or(url.len()));
                    // The request as a server wants it: the path only.
                    (
                        a,
                        head.replacen(target, if path.is_empty() { "/" } else { path }, 1),
                    )
                };
                let authority = authority.replace("10.0.2.2", "127.0.0.1");
                let Ok(mut up) = std::net::TcpStream::connect(&authority) else {
                    let _ = conn.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n");
                    return;
                };
                PROXY_USED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if method == "CONNECT" {
                    let _ = conn.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n");
                } else {
                    let _ = up.write_all(rest.as_bytes());
                }
                let _ = conn.set_read_timeout(None);
                let (mut a, mut b) = (conn.try_clone().unwrap(), up.try_clone().unwrap());
                let t = std::thread::spawn(move || {
                    let _ = std::io::copy(&mut a, &mut b);
                    let _ = b.shutdown(std::net::Shutdown::Write);
                });
                let _ = std::io::copy(&mut up, &mut conn);
                let _ = conn.shutdown(std::net::Shutdown::Both);
                let _ = t.join();
            });
        }
    });
    // netperf over TCP: the header line, data until the end, then the result.
    let tcp = bind(15001)?;
    std::thread::spawn(move || {
        for mut conn in tcp.incoming().flatten() {
            std::thread::spawn(move || {
                let _ = conn.set_read_timeout(Some(Duration::from_secs(30)));
                let mut buf = vec![0u8; 64 << 10];
                let (mut got, mut start, mut header) = (0usize, Instant::now(), true);
                while let Ok(n) = conn.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    if header {
                        header = false;
                        start = Instant::now();
                        got += n - buf[..n]
                            .iter()
                            .position(|&b| b == b'\n')
                            .map_or(n, |i| i + 1);
                    } else {
                        got += n;
                    }
                }
                let us = start.elapsed().as_micros();
                let _ = writeln!(conn, "RESULT {got} {us}");
            });
        }
    });
    // netperf over UDP: count, track the highest sequence number and the jitter (RFC 3550);
    // the end marker gets got, lost, jitter (µs) back.
    let udp = std::net::UdpSocket::bind("127.0.0.1:15001")
        .map_err(|e| format!("test server on UDP port 15001: {e}"))?;
    std::thread::spawn(move || {
        let mut buf = [0u8; 2048];
        let (mut got, mut top, mut jitter, mut last) = (0u64, 0u64, 0i64, None::<i64>);
        let epoch = Instant::now();
        while let Ok((n, from)) = udp.recv_from(&mut buf) {
            if n < 12 {
                continue;
            }
            let seq = u32::from_le_bytes(buf[..4].try_into().unwrap());
            if seq == u32::MAX {
                let mut r = Vec::new();
                for v in [got, top.saturating_sub(got), jitter as u64] {
                    r.extend_from_slice(&v.to_le_bytes());
                }
                let _ = udp.send_to(&r, from);
                (got, top, jitter, last) = (0, 0, 0, None);
                continue;
            }
            // The clocks differ; only the change in transit time counts.
            let sent = u64::from_le_bytes(buf[4..12].try_into().unwrap()) as i64;
            let transit = epoch.elapsed().as_micros() as i64 - sent;
            if let Some(prev) = last {
                jitter += ((transit - prev).abs() - jitter) / 16;
            }
            last = Some(transit);
            got += 1;
            top = top.max(seq as u64 + 1);
        }
    });
    // What `nc` sends: 18091 the capture file, 18092 httpd's certificate (18).
    for (port, file, what) in [
        (18091, pcap_file(), "pcap"),
        (18092, log_dir().join("httpd.pem"), "cert"),
    ] {
        let sink = bind(port)?;
        std::thread::spawn(move || {
            for mut conn in sink.incoming().flatten() {
                let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
                let mut got = Vec::new();
                let _ = conn.read_to_end(&mut got);
                // The run's log directory is made when its first log is written: maybe not yet.
                let saved = fs::create_dir_all(log_dir()).and_then(|()| fs::write(&file, &got));
                let _ = match saved {
                    Ok(()) => write!(conn, "{what}-saved {} bytes", got.len()),
                    Err(e) => write!(conn, "{what}-not-saved: {e}"),
                };
            }
        });
    }
    Ok(())
}

/// a connection from the host to the guest's `port` (through the NAT's forward
/// from 18400 + port): a line, then the end of data.
fn tcp_probe(port: u16, line: &str) -> Result {
    use std::io::{Read, Write};
    std::thread::sleep(Duration::from_secs(1));
    let mut s = std::net::TcpStream::connect(("127.0.0.1", 18400 + port))
        .map_err(|e| format!("port {}: {e}", 18400 + port))?;
    let _ = s.write_all(format!("{line}\n").as_bytes());
    let _ = s.shutdown(std::net::Shutdown::Write);
    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = s.read_to_end(&mut Vec::new());
    Ok(())
}

/// the host's curl fetches the guest's `httpd --tls` (8443, forwarded), trusting
/// the certificate the guest sent; the page must be seOS's.
fn https_from_host() -> Result {
    let pem = log_dir().join("httpd.pem");
    let out = Command::new("curl")
        .args(["-sS", "--max-time", "20", "--cacert"])
        .arg(&pem)
        .arg("https://localhost:8443/")
        .output()
        .map_err(|e| format!("curl: {e}"))?;
    let page = String::from_utf8_lossy(&out.stdout);
    if out.status.success() && page.contains("Hello from seOS") {
        println!("host curl: https://localhost:8443/ verified with the guest's certificate");
        Ok(())
    } else {
        Err(format!(
            "curl --cacert {} https://localhost:8443/: {page}{}",
            pem.display(),
            String::from_utf8_lossy(&out.stderr)
        ))
    }
}

/// the host's OpenSSH client key (made once per run with the host's `ssh-keygen`).
fn ssh_key() -> Result<PathBuf> {
    static KEY: OnceLock<PathBuf> = OnceLock::new();
    if let Some(k) = KEY.get() {
        return Ok(k.clone());
    }
    let dir = log_dir().join("ssh");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let key = dir.join("id_ed25519");
    let _ = fs::remove_file(&key);
    let _ = fs::remove_file(key.with_extension("pub"));
    sh(Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "seos-test", "-f"])
        .arg(&key))?;
    let _ = KEY.set(key.clone());
    Ok(key)
}

/// The step that installs the host's public key as root's `authorized_keys` in the guest.
fn ssh_authorize_step() -> Step<'static> {
    let line = ssh_key()
        .and_then(|k| fs::read_to_string(k.with_extension("pub")).map_err(|e| e.to_string()))
        .unwrap_or_default();
    let cmd = format!(
        "mkdir /root/.ssh; echo '{}' > /root/.ssh/authorized_keys; echo keys-set\r",
        line.trim()
    );
    Step::Send(cmd.leak())
}

/// OpenSSH on the host to the guest's sshd (port 2222, forwarded to 22): `args` after the
/// common options; `stdin` fed slowly (a line, then a pause), `askpass` a password.
fn ssh_run(args: &[&str], stdin: &[&str], askpass: Option<&str>) -> Result<(i32, String)> {
    ssh_tool("ssh", args, stdin, askpass)
}

/// `ssh`, `scp` or `sftp` with the common options (scp and sftp take `-P`).
fn ssh_tool(
    tool: &str,
    args: &[&str],
    stdin: &[&str],
    askpass: Option<&str>,
) -> Result<(i32, String)> {
    ssh_tool_at("2222", tool, args, stdin, askpass)
}

/// `ssh_tool` to the host's `port` (2222: the guest's eth0, 2223: its eth1).
fn ssh_tool_at(
    port: &str,
    tool: &str,
    args: &[&str],
    stdin: &[&str],
    askpass: Option<&str>,
) -> Result<(i32, String)> {
    use std::io::Write;
    let mut cmd = Command::new(tool);
    cmd.args([
        if tool == "ssh" { "-p" } else { "-P" },
        port,
        "-o",
        "StrictHostKeyChecking=no",
        "-o",
        "UserKnownHostsFile=/dev/null",
        "-o",
        "LogLevel=ERROR",
        "-o",
        "ConnectTimeout=15",
        // Only the test's key: never the user's agent or personal keys.
        "-o",
        "IdentitiesOnly=yes",
        "-o",
        "IdentityAgent=none",
    ]);
    match askpass {
        Some(pw) => {
            let script = log_dir().join("ssh/askpass.sh");
            fs::create_dir_all(log_dir().join("ssh")).map_err(|e| e.to_string())?;
            fs::write(&script, format!("#!/bin/sh\necho '{pw}'\n")).map_err(|e| e.to_string())?;
            sh(Command::new("chmod").arg("700").arg(&script))?;
            cmd.args([
                "-o",
                "PubkeyAuthentication=no",
                "-o",
                "PreferredAuthentications=password",
            ])
            .env("SSH_ASKPASS", &script)
            .env("SSH_ASKPASS_REQUIRE", "force")
            .env("DISPLAY", ":0");
        }
        None => {
            cmd.args(["-o", "BatchMode=yes", "-i"]).arg(ssh_key()?);
        }
    }
    let mut child = cmd
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("ssh: {e}"))?;
    let mut input = child.stdin.take().unwrap();
    for line in stdin {
        std::thread::sleep(Duration::from_millis(1500));
        let _ = input.write_all(line.as_bytes());
        let _ = input.flush();
    }
    if !stdin.is_empty() {
        std::thread::sleep(Duration::from_millis(1500));
    }
    drop(input);
    // Never wait forever (a hung sshd once held a test for 14 hours).
    let start = Instant::now();
    while child.try_wait().map_err(|e| e.to_string())?.is_none() {
        if start.elapsed() > Duration::from_secs(180) {
            let _ = child.kill();
            return Err(format!("{tool} {args:?}: no answer in 180 s (killed)"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok((out.status.code().unwrap_or(-1), text))
}

fn ssh_expect(
    what: &str,
    args: &[&str],
    stdin: &[&str],
    pw: Option<&str>,
    want: &[&str],
) -> Result {
    let (_, out) = ssh_run(args, stdin, pw)?;
    match want.iter().find(|w| !out.contains(*w)) {
        None => {
            println!("ssh {what}: ok");
            Ok(())
        }
        Some(w) => {
            // Again with -vvv, kept whole in the log directory, for the report.
            let mut verbose = vec!["-vvv"];
            verbose.extend_from_slice(args);
            let (_, v) = ssh_run(&verbose, stdin, pw).unwrap_or_default();
            let _ = fs::write(log_dir().join(format!("ssh-{what}.log")), &v);
            let tail: Vec<&str> = v.lines().rev().take(25).collect();
            let msg = format!(
                "ssh {what}: no {w:?} in {out:?}; ssh -v ends:\n{}",
                tail.into_iter().rev().collect::<Vec<_>>().join("\n")
            );
            println!("{msg}");
            SSH_FAILURES.lock().unwrap().push(msg);
            Ok(())
        }
    }
}

/// SSH checks that failed: kept until the guest's sshd log is printed (`ssh_report`).
static SSH_FAILURES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn ssh_report() -> Result {
    let f = SSH_FAILURES.lock().unwrap();
    if f.is_empty() {
        Ok(())
    } else {
        Err(f.join("\n\n"))
    }
}

/// Garbage to sshd: 40 connections, each with random bytes after the banner (or instead of
/// it); then a real login must still work.
fn ssh_garbage() -> Result {
    use std::io::{Read, Write};
    let mut seed = 0x5e05_u64;
    for i in 0..40 {
        let Ok(mut s) = std::net::TcpStream::connect("127.0.0.1:2222") else {
            continue;
        };
        let _ = s.set_read_timeout(Some(Duration::from_millis(300)));
        if i % 2 == 0 {
            let _ = s.write_all(b"SSH-2.0-fuzz\r\n");
        }
        let mut junk = vec![0u8; 64 + (i * 97) % 2000];
        for b in junk.iter_mut() {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            *b = seed as u8;
        }
        let _ = s.write_all(&junk);
        let _ = s.read(&mut [0u8; 256]);
    }
    println!("ssh garbage: 40 connections sent");
    ssh_expect(
        "after garbage",
        &["root@127.0.0.1", "echo still-serving"],
        &[],
        None,
        &["still-serving"],
    )
}

/// the host's files for the SFTP checks.
fn sftp_dir() -> PathBuf {
    let d = log_dir().join("sftp");
    let _ = fs::create_dir_all(&d);
    d
}

fn sha256_file(p: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let data = fs::read(p).map_err(|e| format!("{}: {e}", p.display()))?;
    Ok(Sha256::digest(&data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// Copies with scp, timed; `MB/s`.
fn scp_timed(from: &str, to: &str) -> Result<u64> {
    let start = Instant::now();
    let (code, out) = ssh_tool("scp", &["-q", from, to], &[], None)?;
    if code != 0 {
        return Err(format!("scp {from} {to}: {code} {out}"));
    }
    let us = start.elapsed().as_micros().max(1) as u64;
    Ok((SFTP_BIG as u64) * 1_000_000 / us / (1 << 20))
}

const SFTP_BIG: usize = 48 << 20;

/// 48 MiB of random bytes up to seOS's disk and back; the same bytes, and the speed.
fn sftp_big() -> Result {
    let d = sftp_dir();
    let (up, down) = (d.join("big"), d.join("big-back"));
    let mut data = vec![0u8; SFTP_BIG];
    let mut x = 0x9e37_79b9_7f4a_7c15_u64;
    for b in data.iter_mut() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = x as u8;
    }
    fs::write(&up, &data).map_err(|e| e.to_string())?;
    let _ = fs::remove_file(&down);
    let mbps_up = scp_timed(&up.display().to_string(), "root@127.0.0.1:/root/big")?;
    let mbps_down = scp_timed("root@127.0.0.1:/root/big", &down.display().to_string())?;
    let (a, b) = (sha256_file(&up)?, sha256_file(&down)?);
    println!("METRIC sftp_upload_mbps={mbps_up}");
    println!("METRIC sftp_download_mbps={mbps_down}");
    if a != b {
        return Err(format!("scp round trip: {a} != {b}"));
    }
    println!("sftp: 48 MiB up ({mbps_up} MB/s) and back ({mbps_down} MB/s), same SHA-256");
    // the card's driver ends during a download (another SSH session restarts it, through
    // the same card): the session answers and the file arrives whole (TCP sends the lost frames).
    let _ = fs::remove_file(&down);
    let target = down.display().to_string();
    let copy = std::thread::spawn(move || scp_timed("root@127.0.0.1:/root/big", &target));
    std::thread::sleep(Duration::from_millis(500));
    let (code, out) = ssh_run(&["root@127.0.0.1", "svc restart nic0"], &[], None)?;
    let during = !copy.is_finished();
    if code != 0 || !out.contains("nic0 restarted") {
        return Err(format!("svc restart nic0 over SSH: {code} {out:?}"));
    }
    if !during {
        return Err("the download ended before nic0 restarted: nothing tested".into());
    }
    let mbps = copy.join().map_err(|_| "scp thread panicked")??;
    if sha256_file(&down)? != a {
        return Err("download through a nic restart: SHA-256 differs".into());
    }
    println!("sftp: 48 MiB down through a nic0 restart ({mbps} MB/s), same SHA-256");
    // the same through a crash of the card's driver (`kill nic`, test builds),
    // frames still coming in: the earlier VirtualBox case. init starts it again at once.
    let _ = fs::remove_file(&down);
    let target = down.display().to_string();
    let copy = std::thread::spawn(move || scp_timed("root@127.0.0.1:/root/big", &target));
    std::thread::sleep(Duration::from_millis(500));
    let (code, out) = ssh_run(
        &["root@127.0.0.1", "kill nic; echo kill-code=$?"],
        &[],
        None,
    )?;
    let during = !copy.is_finished();
    if code != 0 || !out.contains("kill-code=0") {
        return Err(format!("kill nic over SSH: {code} {out:?}"));
    }
    if !during {
        return Err("the download ended before nic was killed: nothing tested".into());
    }
    let mbps = copy.join().map_err(|_| "scp thread panicked")??;
    if sha256_file(&down)? != a {
        return Err("download through a nic crash: SHA-256 differs".into());
    }
    println!("sftp: 48 MiB down through a nic crash ({mbps} MB/s), same SHA-256");
    let _ = fs::remove_file(&up);
    let _ = fs::remove_file(&down);
    Ok(())
}

/// An `sftp -b` session: directories, put, ls, rename, get, removals.
fn sftp_batch() -> Result {
    let d = sftp_dir();
    fs::write(d.join("a.txt"), "hello over sftp\n").map_err(|e| e.to_string())?;
    let batch = d.join("batch");
    fs::write(
        &batch,
        format!(
            "mkdir /root/sd\ncd /root/sd\nput {a} a.txt\nls -l\nrename a.txt b.txt\nget b.txt {b}\nrm b.txt\ncd /root\nrmdir /root/sd\n",
            a = d.join("a.txt").display(),
            b = d.join("b.txt").display()
        ),
    )
    .map_err(|e| e.to_string())?;
    let b = batch.display().to_string();
    let (code, out) = ssh_tool("sftp", &["-b", &b, "root@127.0.0.1"], &[], None)?;
    let back = fs::read_to_string(d.join("b.txt")).unwrap_or_default();
    if code != 0 || !out.contains("a.txt") || back != "hello over sftp\n" {
        return Err(format!("sftp -b: {code} {out:?}, got back {back:?}"));
    }
    println!("sftp batch: ok");
    Ok(())
}

/// bob may not write into /root, but may into /tmp; /tmp holds 2 MiB (1 MiB fits, 3 do not).
fn sftp_permissions() -> Result {
    let d = sftp_dir();
    let (one, three) = (d.join("one"), d.join("three"));
    fs::write(&one, vec![7u8; 1 << 20]).map_err(|e| e.to_string())?;
    fs::write(&three, vec![7u8; 3 << 20]).map_err(|e| e.to_string())?;
    let one = one.display().to_string();
    let three = three.display().to_string();
    let (code, out) = ssh_tool(
        "scp",
        &["-q", &one, "bob@127.0.0.1:/root/x"],
        &[],
        Some("bob-pw"),
    )?;
    let mut errors = Vec::new();
    if code == 0 || !out.to_lowercase().contains("permission denied") {
        errors.push(format!("bob writing /root: {code} {out:?}"));
    }
    let (code, out) = ssh_tool(
        "scp",
        &["-q", &one, "bob@127.0.0.1:/tmp/one"],
        &[],
        Some("bob-pw"),
    )?;
    if code != 0 {
        errors.push(format!("bob writing /tmp: {code} {out:?}"));
    }
    let (code, out) = ssh_tool(
        "scp",
        &["-q", &three, "root@127.0.0.1:/tmp/three"],
        &[],
        None,
    )?;
    if code == 0 {
        errors.push(format!("3 MiB into a 2 MiB /tmp was accepted: {out:?}"));
    }
    if errors.is_empty() {
        println!("sftp permissions and /tmp limit: ok");
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// The key seOS's ssh-keygen made, read by the host's: its private file gives the same public
/// key, and the fingerprint the host computes is noted for `check_keygen`.
static KEYGEN_FP: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

fn keygen_check() -> Result {
    let d = sftp_dir();
    let (k, kp) = (d.join("gk"), d.join("gk.pub"));
    let _ = fs::remove_file(&k);
    let _ = fs::remove_file(&kp);
    for (from, to) in [
        ("root@127.0.0.1:/root/gk", &k),
        ("root@127.0.0.1:/root/gk.pub", &kp),
    ] {
        let (code, out) = ssh_tool("scp", &["-q", from, &to.display().to_string()], &[], None)?;
        if code != 0 {
            return Err(format!("scp {from}: {out}"));
        }
    }
    sh(Command::new("chmod").arg("600").arg(&k))?;
    let derived = stdout(Command::new("ssh-keygen").arg("-y").arg("-f").arg(&k))?;
    let public = fs::read_to_string(&kp).map_err(|e| e.to_string())?;
    let key_of = |l: &str| l.split_whitespace().take(2).collect::<Vec<_>>().join(" ");
    if key_of(&derived) != key_of(&public) {
        return Err(format!(
            "host ssh-keygen -y gives {derived:?}, seOS wrote {public:?}"
        ));
    }
    let fp = stdout(Command::new("ssh-keygen").arg("-l").arg("-f").arg(&kp))?;
    let fp = fp.split_whitespace().nth(1).unwrap_or("").to_string();
    println!("ssh-keygen: the host reads seOS's key ({fp})");
    *KEYGEN_FP.lock().unwrap() = fp;
    Ok(())
}

/// The fingerprint seOS's ssh-keygen printed is the host's.
fn check_keygen(out: &str) -> Result {
    let fp = KEYGEN_FP.lock().unwrap().clone();
    if fp.is_empty() || !out.contains(&fp) {
        return Err(format!(
            "ssh-keygen: seOS did not print the host's fingerprint {fp:?}"
        ));
    }
    Ok(())
}

/// Random bytes to the sftp subsystem, 30 times; sshd and sftp keep working.
fn sftp_garbage() -> Result {
    use std::io::Write;
    let mut x = 0x1234_5678_9abc_def0_u64;
    for i in 0..30 {
        let mut junk = vec![0u8; 64 + i * 523];
        for b in junk.iter_mut() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = x as u8;
        }
        if i % 3 == 0 && junk.len() > 9 {
            // A plausible packet: length, then a known type and an id; the rest random.
            let n = (junk.len() - 4) as u32;
            junk[..4].copy_from_slice(&n.to_be_bytes());
            junk[4] = [1u8, 3, 5, 6, 11, 12, 16][i % 7];
        }
        let mut child = Command::new("ssh")
            .args([
                "-p",
                "2222",
                "-o",
                "StrictHostKeyChecking=no",
                "-o",
                "UserKnownHostsFile=/dev/null",
            ])
            .args([
                "-o",
                "LogLevel=ERROR",
                "-o",
                "BatchMode=yes",
                "-o",
                "IdentitiesOnly=yes",
            ])
            .args(["-o", "IdentityAgent=none", "-i"])
            .arg(ssh_key()?)
            .args(["-s", "root@127.0.0.1", "sftp"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| e.to_string())?;
        let mut input = child.stdin.take().unwrap();
        let _ = input.write_all(&junk);
        drop(input);
        let _ = child.wait();
    }
    println!("sftp garbage: 30 sessions sent");
    sftp_batch()
}

/// WebAssembly modules (`run`, /bin/wasm): arguments and exit code, a trap that
/// ends the command only, the WASI calls offered and one that is not; then over SSH.
fn wasm_steps() -> Vec<Step<'static>> {
    // SIMD, and as many functions as the memory allows.
    let mut steps = wasi::steps();
    steps.extend([
        Step::Send("run /usr/share/wasm/hello.wasm a b; echo code=$?\r"),
        Step::Expect("hello from wasm"),
        Step::Expect("arg 2: b"),
        Step::Expect("code=3"),
        Step::Expect("> "),
        Step::Send("run /usr/share/wasm/trap.wasm; echo code=$?\r"),
        Step::Expect("trap: wasm `unreachable` instruction executed"),
        Step::Expect("code=134"),
        Step::Expect("> "),
        Step::Send("run /usr/share/wasm/probe.wasm\r"),
        Step::Expect("wall clock: ok"),
        Step::Expect("monotonic: ok"),
        Step::Expect("random: ok"),
        Step::Expect("env HOME: /root"),
        Step::Expect("sched_yield: 0"),
        Step::Expect("fd_dup: 52"),
        Step::Expect("> "),
        Step::Send("run /bin/wasm; echo code=$?\r"),
        Step::Expect("not a WebAssembly module"),
        Step::Expect("code=1"),
        Step::Expect("> "),
        Step::Send("run /usr/share/wasm/bad-imports.wasm; echo code=$?\r"),
        Step::Expect("section 2 claims 638280 entries in 86 bytes"),
        Step::Expect("code=1"),
        Step::Expect("> "),
        // the official WASI tests, and real applications, over SSH.
        Step::Do(&wasi::suite),
        Step::Do(&wasi::apps),
        // ADR-42: the same modules, compiled and signed, on /bin/aot.
        Step::Do(&aot_pass),
        // ADR-44: packet-filter plugins.
        Step::Do(&netfilter_pass),
        // files in a directory given; every way out of one blocked; a manifest
        // decides alone.
        Step::Send("mkdir /tmp/wbox; run --dir /tmp/wbox:/ /usr/share/wasm/files.wasm\r"),
        Step::Expect("files: all ok"),
        Step::Expect("> "),
        // The same on the disk (ext2): the host's e2fsck after the demo checks what a file
        // removed while open left.
        Step::Send("mkdir /root/wbox; run --dir /root/wbox:/ /usr/share/wasm/files.wasm\r"),
        Step::Expect("files: all ok"),
        Step::Expect("> "),
        Step::Send("run --dir /usr/local/share/wasm/box:/ /usr/share/wasm/escape.wasm\r"),
        Step::Expect("inside: ok"),
        Step::Expect("escape: all blocked"),
        Step::Expect("> "),
        Step::Send("run --dir /tmp:/ /usr/share/wasm/beat.wasm; echo code=$?\r"),
        Step::Expect("its manifest decides"),
        Step::Expect("code=2"),
        Step::Expect("> "),
        // sockets by a module's net rules only. Nothing given: no network; a
        // manifest's port only; the web example reached from here and from the host.
        Step::Send("run /usr/share/wasm/netprobe.wasm\r"),
        Step::Expect("netprobe: listen 2, connect 2"),
        Step::Expect("netprobe: no network"),
        Step::Expect("> "),
        Step::Send("run /usr/share/wasm/examples/web.wasm 82; echo code=$?\r"),
        Step::Expect("cannot listen on 82: Permission denied"),
        Step::Expect("code=1"),
        Step::Expect("> "),
        Step::Send("run /usr/share/wasm/examples/web.wasm &\r"),
        Step::Expect("web: serving on port 80"),
        Step::Send(
            "run --net 'connect tcp localhost:80' /usr/share/wasm/netprobe.wasm get localhost 80\r",
        ),
        Step::Expect("HTTP/1.0 200 OK"),
        Step::Expect("Hello from WebAssembly on seOS"),
        Step::Expect("netprobe: got "),
        Step::Expect("> "),
        Step::Do(&wasm_web_from_host),
        Step::Send("run /usr/share/wasm/examples/counter.wasm &\r"),
        Step::Expect("counter: counting on port 8081"),
        Step::Send(
            "run --net 'connect tcp localhost:8081' /usr/share/wasm/netprobe.wasm get localhost 8081 | grep hits; run --net 'connect tcp localhost:8081' /usr/share/wasm/netprobe.wasm get localhost 8081 | grep hits\r",
        ),
        Step::Expect("hits: 1"),
        Step::Expect("hits: 2"),
        Step::Expect("> "),
        Step::Send("echo one two three | run /usr/share/wasm/examples/wc.wasm\r"),
        Step::Expect("      1       3      14"),
        Step::Expect("> "),
        Step::Send("run --dir /etc /usr/share/wasm/examples/grep.wasm daemon /etc/services\r"),
        Step::Expect("[daemon httpd]"),
        Step::Expect("> "),
        // ten modules at once (web, counter and eight ticks) while modules fail on
        // purpose from an SSH session; every tick finishes on time.
        Step::Send("run /usr/share/wasm/tick.wasm 1 90 &\r"),
        Step::Expect("> "),
        Step::Send("run /usr/share/wasm/tick.wasm 2 90 &\r"),
        Step::Expect("> "),
        Step::Send("run /usr/share/wasm/tick.wasm 3 90 &\r"),
        Step::Expect("> "),
        Step::Send("run /usr/share/wasm/tick.wasm 4 90 &\r"),
        Step::Expect("> "),
        Step::Send("run /usr/share/wasm/tick.wasm 5 90 &\r"),
        Step::Expect("> "),
        Step::Send("run /usr/share/wasm/tick.wasm 6 90 &\r"),
        Step::Expect("> "),
        Step::Send("run /usr/share/wasm/tick.wasm 7 90 &\r"),
        Step::Expect("> "),
        Step::Send("run /usr/share/wasm/tick.wasm 8 90 &\r"),
        Step::Expect("> "),
        Step::Send("ps\r"),
        Step::Expect("> "),
        Step::Do(&crash_suite),
        Step::Do(&loop_ping),
        Step::Expect(": done, 90 s in 9"),
        Step::Expect(": done, 90 s in 9"),
        Step::Expect(": done, 90 s in 9"),
        Step::Expect(": done, 90 s in 9"),
        Step::Expect(": done, 90 s in 9"),
        Step::Expect(": done, 90 s in 9"),
        Step::Expect(": done, 90 s in 9"),
        Step::Expect(": done, 90 s in 9"),
        // The prompt came before the ticks' lines: ask for a new one.
        Step::Send("\r"),
        Step::Expect("> "),
        // A process is named as the command was: `run`.
        Step::Send("kill run; echo kill-code=$?\r"),
        Step::Expect("kill-code=0"),
        Step::Expect("> "),
        // ADR-39: processes that grab all the RAM, sockets, TCP buffers, open
        // files and shared tokens they are given; meanwhile a new SSH session logs in and
        // works. Every process's memory comes back (the host compares the two `free`s).
        // a heap gives memory back (but for its 8 MiB slack).
        Step::Send("shrink\r"),
        Step::Expect("shrink: given back"),
        Step::Expect("> "),
        Step::Send("free | grep KiB > /root/free-before; grab mem &\r"),
        Step::Expect("grab: holding "),
        Step::Send("grab socks &\r"),
        Step::Expect("grab: holding "),
        Step::Send("grab tcp &\r"),
        Step::Expect("grab: holding "),
        Step::Send("grab files &\r"),
        Step::Expect("grab: holding "),
        Step::Send("grab shares &\r"),
        Step::Expect("grab: holding "),
        Step::Do(&ssh_under_grab),
        Step::Send("kill grab; echo kill-code=$?\r"),
        Step::Expect("kill-code=0"),
        Step::Send("sleep 1; free | grep KiB > /root/free-after; echo free-saved\r"),
        Step::Expect("free-saved"),
        Step::Expect("> "),
        // A WebAssembly daemon for svcmgr from the next boot (the reboot below).
        Step::Send(
            "mkdir /var/lib/beat; echo '[daemon beat]' >> /etc/services; echo 'binary = /bin/wasm' >> /etc/services; echo 'args = /usr/share/wasm/beat.wasm' >> /etc/services; echo 'user = root' >> /etc/services; echo beat-set\r",
        ),
        Step::Expect("beat-set"),
        Step::Expect("> "),
        Step::Do(&wasm_over_ssh),
    ]);
    steps
}

/// the host's `GET /` of the WebAssembly web server (`web.wasm` on the guest's
/// port 80, the host's 8080), as a browser on the Mac does; then 8 MB from it, timed.
fn wasm_web_from_host() -> Result {
    use std::io::{Read, Write};
    let get = |path: &str| -> std::result::Result<Vec<u8>, String> {
        let mut s = std::net::TcpStream::connect("127.0.0.1:8080")
            .map_err(|e| format!("port 8080: {e}"))?;
        s.set_read_timeout(Some(Duration::from_secs(30)))
            .map_err(|e| e.to_string())?;
        write!(s, "GET {path} HTTP/1.0\r\n\r\n").map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        s.read_to_end(&mut out)
            .map_err(|e| format!("GET {path}: {e}"))?;
        Ok(out)
    };
    let page = String::from_utf8_lossy(&get("/")?).into_owned();
    if !page.starts_with("HTTP/1.0 200 OK") || !page.contains("Hello from WebAssembly on seOS") {
        return Err(format!("wasm web page from the host: {page:?}"));
    }
    let start = Instant::now();
    let body = get("/bytes/8000000")?;
    let secs = start.elapsed().as_secs_f64();
    if body.len() < 8_000_000 {
        return Err(format!("wasm web: {} bytes of 8000000", body.len()));
    }
    println!(
        "wasm web: page from the host through 8080; 8 MB in {:.0} ms ({:.1} MB/s)",
        secs * 1000.0,
        8.0 / secs
    );
    Ok(())
}

/// each way `crash.wasm` fails ends that module only, with its own exit code; the
/// SSH session that ran them goes on. While one loops, the gateway answers `ping` within 1 ms;
/// afterwards the WebAssembly web server still serves the host.
fn crash_suite() -> Result {
    let crash = "/usr/share/wasm/crash.wasm";
    let line = format!(
        "run {crash} oob; echo oob=$?; run {crash} stack; echo stack=$?; run {crash} alloc; echo alloc=$?; \
         run --fuel 200 {crash} clock; echo clock=$?"
    );
    let (code, out) = ssh_run(&["root@127.0.0.1", &line], &[], None)?;
    for want in ["oob=134", "stack=134", "alloc=134", "clock=152"] {
        if !out.contains(want) {
            return Err(format!(
                "crash.wasm over SSH: no {want:?} in {out:?} (exit {code})"
            ));
        }
    }
    // The endless loop alone, timed on the host (SSH's own time included).
    let start = Instant::now();
    let (_, out) = ssh_run(
        &[
            "root@127.0.0.1",
            &format!("run --fuel 200 {crash} loop; echo loop=$?"),
        ],
        &[],
        None,
    )?;
    if !out.contains("loop=152") {
        return Err(format!("crash.wasm loop over SSH: {out:?}"));
    }
    println!(
        "crash: oob, stack, alloc trapped (134); loop and clock stopped (152); 200 M instructions in {:.1} s",
        start.elapsed().as_secs_f64()
    );
    wasm_web_from_host()
}

/// ADR-42: the WebAssembly tests again on `/bin/aot`, over SSH: the official WASI
/// tests, the applications, files and the escape tests, traps and CPU limits, and the ways a
/// compiled module is refused (`sectest` checks the signature itself).
fn aot_pass() -> Result {
    AOT.store(true, Ordering::Relaxed);
    let r = aot_checks();
    AOT.store(false, Ordering::Relaxed);
    r
}

/// ADR-44: packet-filter plugins, on `wasmi` (a copy with no `.aot` beside it) and
/// on `aot`: `block` drops what goes to QEMU's DNS address while SSH (through 10.0.2.2) goes
/// on, and lets it through again once unloaded; a plugin that traps, or never answers, costs
/// nothing but its default (frames pass) and goes.
fn netfilter_pass() -> Result {
    let ssh = |cmd: &str| -> Result<String> {
        let (_, out) = ssh_run(&["root@127.0.0.1", cmd], &[], None)?;
        Ok(out.replace("\r\n", "\n"))
    };
    let nf = "/usr/share/wasm/netfilter";
    let ok = |out: &str, wants: &[&str]| -> Result {
        match wants.iter().find(|w| !out.contains(*w)) {
            Some(w) => Err(format!("netfilter: no {w:?} in {out:?}")),
            None => Ok(()),
        }
    };
    for (engine, plugin) in [
        ("wasm", "/tmp/nf-block.wasm".to_string()),
        ("aot", format!("{nf}/block.wasm")),
    ] {
        let out = ssh(&format!(
            "cp {nf}/block.wasm /tmp/nf-block.wasm; echo before; ping -c 1 10.0.2.3 | grep received; \
             fw plugin load {plugin} {nf}/test-blocked.txt; echo during; ping -c 2 10.0.2.3 | grep received; \
             echo gateway; ping -c 1 10.0.2.2 | grep received; fw plugin list; fw plugin unload; sleep 1; \
             echo after; ping -c 1 10.0.2.3 | grep received; fw plugin list"
        ))?;
        ok(
            &out,
            &[
                "before\n1 sent, 1 received",
                "attached (pid",
                &format!(", {engine})"),
                "during\n2 sent, 0 received",
                "gateway\n1 sent, 1 received",
                "after\n1 sent, 1 received",
                "no plugin is loaded",
            ],
        )
        .map_err(|e| format!("{e} ({engine})"))?;
        if !out.contains(" dropped") || out.contains(" 0 dropped") {
            return Err(format!(
                "netfilter ({engine}): block counted no drop: {out:?}"
            ));
        }
    }
    // Failures: the network goes on, the plugin goes.
    for mode in ["trap", "loop"] {
        let out = ssh(&format!(
            "fw plugin load {nf}/faulty.wasm {nf}/{mode}.txt; echo ping; ping -c 3 10.0.2.3 | grep received; \
             sleep 2; fw plugin list; echo gateway; ping -c 1 10.0.2.2 | grep received"
        ))?;
        ok(
            &out,
            &[
                "attached (pid",
                "ping\n3 sent,",
                "no plugin is loaded",
                "gateway\n1 sent, 1 received",
            ],
        )
        .map_err(|e| format!("{e} (faulty {mode})"))?;
        // Its frames got the default: they passed.
        if out.contains("3 sent, 0 received") {
            return Err(format!("netfilter: faulty {mode}: nothing passed: {out:?}"));
        }
    }
    println!(
        "netfilter: block on wasmi and aot (dropped, then let through once unloaded); a plugin that traps or loops: the network went on, the plugin went"
    );
    Ok(())
}

fn aot_checks() -> Result {
    let ssh = |cmd: &str| -> Result<String> {
        let (_, out) = ssh_run(&["root@127.0.0.1", cmd], &[], None)?;
        Ok(out.replace("\r\n", "\n"))
    };
    let w = "/usr/share/wasm";
    let run = run_cmd();
    let checks: &[(String, &[&str])] = &[
        (
            format!("{run} {w}/hello.wasm a b; echo code=$?"),
            &["hello from wasm", "arg 2: b", "code=3"],
        ),
        (
            format!("{run} {w}/hello.aot; echo code=$?"),
            &["arg 0: /usr/share/wasm/hello.aot", "code=3"],
        ),
        (
            format!("{run} {w}/trap.wasm; echo code=$?"),
            &[
                "trap: wasm trap: wasm `unreachable` instruction executed",
                "code=134",
            ],
        ),
        (
            format!("{run} {w}/probe.wasm"),
            &[
                "wall clock: ok",
                "monotonic: ok",
                "random: ok",
                "sched_yield: 0",
                "fd_dup: 52",
            ],
        ),
        (
            format!("{run} {w}/simd.wasm; echo code=$?"),
            &["simd: ok", "code=0"],
        ),
        (
            format!("rm -r /tmp/abox; mkdir /tmp/abox; {run} --dir /tmp/abox:/ {w}/files.wasm"),
            &["files: all ok"],
        ),
        (
            format!("rm -r /root/abox; mkdir /root/abox; {run} --dir /root/abox:/ {w}/files.wasm"),
            &["files: all ok"],
        ),
        (
            format!("{run} --dir /usr/local/share/wasm/box:/ {w}/escape.wasm"),
            &["inside: ok", "escape: all blocked"],
        ),
        (
            format!("{run} {w}/netprobe.wasm"),
            &["netprobe: listen 2, connect 2", "netprobe: no network"],
        ),
        (
            format!(
                "{run} {w}/crash.wasm oob; echo oob=$?; {run} {w}/crash.wasm stack; echo stack=$?; \
                 {run} {w}/crash.wasm alloc; echo alloc=$?; {run} --fuel 200 {w}/crash.wasm clock; echo clock=$?; \
                 {run} --fuel 200 {w}/crash.wasm loop; echo loop=$?"
            ),
            &["oob=134", "stack=134", "alloc=134", "clock=152", "loop=152"],
        ),
        // Refused: no .aot beside the .wasm; an .aot compiled from another module.
        (
            format!("cp {w}/hello.wasm /tmp/h.wasm; {run} /tmp/h.wasm; echo code=$?"),
            &["/tmp/h.aot: not found", "code=1"],
        ),
        (
            format!("cp {w}/trap.aot /tmp/h.aot; {run} /tmp/h.wasm; echo code=$?"),
            &["/tmp/h.aot: not compiled from /tmp/h.wasm", "code=1"],
        ),
        // A manifest may ask for it (beat's box, with `engine = "aot"` added).
        (
            format!(
                "rm -r /tmp/ab; mkdir /tmp/ab; cp {w}/hello.wasm /tmp/ab/h.wasm; cp {w}/hello.aot /tmp/ab/h.aot; \
                 echo 'engine = \"aot\"' > /tmp/ab/h.toml; run /tmp/ab/h.wasm x; echo code=$?; ps"
            ),
            &["arg 1: x", "code=3"],
        ),
    ];
    for (cmd, wants) in checks {
        let out = ssh(cmd)?;
        if let Some(missing) = wants.iter().find(|w| !out.contains(*w)) {
            return Err(format!("aot: {cmd}: no {missing:?} in {out:?}"));
        }
    }
    // the modules wasmi 2.0.2 got wrong (vendor/wasmi_ir) give the same answers here.
    let out = ssh(&wasi::REGRESS
        .trim_end_matches('\r')
        .replace("run ", "run --engine aot "))?;
    for want in ["store-lane=0", "f1=134", "f2=134", "f3=134", "f4=134"] {
        if !out.contains(want) {
            return Err(format!("aot: regression modules: no {want:?} in {out:?}"));
        }
    }
    // ADR-43: a WASI Preview 2 component; `run` sends it to /bin/aot by itself.
    // Its `exit(3)` ends with 1: WASI 0.2's `exit` takes ok or error (`exit-with-code` is still
    // unstable), as on Wasmtime elsewhere.
    let p = format!("{w}/p2");
    let components: [(String, &[&str]); 9] = [
        (
            format!("run {p}/hello.wasm a b; echo code=$?"),
            &["hello from wasm", "arg 2: b", "code=1"],
        ),
        (
            format!("run --env HOME=/h {p}/probe2.wasm"),
            &["wall clock: ok", "sleep: ok", "env HOME: /h", "to stderr"],
        ),
        // wasi:filesystem, in memory and on ext2; every way out of the box blocked.
        (
            format!("rm -r /tmp/pbox; mkdir /tmp/pbox; run --dir /tmp/pbox:/ {p}/files.wasm"),
            &["files: all ok"],
        ),
        (
            format!("rm -r /root/pbox; mkdir /root/pbox; run --dir /root/pbox:/ {p}/files.wasm"),
            &["files: all ok"],
        ),
        (
            format!("run --dir /usr/local/share/wasm/box:/ {p}/escape2.wasm"),
            &["inside: ok", "hard link in: ok", "escape2: all blocked"],
        ),
        // wasi:sockets: nothing without rules; TCP and UDP to itself with them, nothing more.
        (
            format!("run {p}/netprobe2.wasm none"),
            &["netprobe2: no network"],
        ),
        (
            format!(
                "run --net 'listen tcp 5600' --net 'connect tcp localhost:5600' --net 'listen udp 5601' \
                 --net 'connect udp localhost:5601' {p}/netprobe2.wasm loop 5600"
            ),
            &[
                "tcp: ok",
                "udp: ok",
                "other port: blocked",
                "lookup of another name: blocked",
            ],
        ),
        // The crash suite: a trap ends with 134, the CPU limit with 152, as for modules.
        (
            format!(
                "run {p}/crash.wasm oob; echo oob=$?; run {p}/crash.wasm stack; echo stack=$?; \
                 run {p}/crash.wasm alloc; echo alloc=$?; run --fuel 200 {p}/crash.wasm clock; echo clock=$?; \
                 run --fuel 200 {p}/crash.wasm loop; echo loop=$?"
            ),
            &["oob=134", "stack=134", "alloc=134", "clock=152", "loop=152"],
        ),
        // wasi:http: served on its `listen tcp` port, one store per request; outgoing requests
        // where a rule allows (counter.wasm on 8081), refused elsewhere. The count goes after:
        // the console demo expects counter.wasm's first hit.
        (
            format!(
                "run {w}/examples/counter.wasm & run --net 'listen tcp 8082' --net 'connect tcp localhost:8081' \
                 {w}/examples/hello_http.wasm & sleep 2; fetch http://localhost:8082/; \
                 fetch -H 'X-Test: yes' http://localhost:8082/echo?x=1; fetch http://localhost:8082/proxy/localhost:8081; \
                 fetch http://localhost:8082/proxy/localhost:22; fetch http://localhost:8082/nope; kill aot; kill run; \
                 rm /var/lib/counter/hits"
            ),
            &[
                "Hello from a WASI 0.2 component on seOS",
                "Get /echo?x=1",
                "x-test: yes",
                "proxy: localhost:8081 answered 200",
                "proxy: localhost:22: ErrorCode::HttpRequestDenied",
                "HTTP/1.1 502 Bad Gateway",
                "not found",
            ],
        ),
    ];
    // `https://` from a component: the host's test CA trusted through
    // /etc/ssl/ca.pem (root's), a certificate it signed accepted, a self-signed one refused.
    let https = format!(
        "fetch -o /etc/ssl/ca.pem http://10.0.2.2:18081/ca.pem; run --net 'listen tcp 8083' \
         --net 'connect tcp 10.0.2.2:18443' --net 'connect tcp 10.0.2.2:18445' {w}/examples/hello_http.wasm & \
         sleep 2; fetch http://localhost:8083/proxy-https/10.0.2.2:18443; \
         fetch http://localhost:8083/proxy-https/10.0.2.2:18445; kill aot; rm /etc/ssl/ca.pem"
    );
    let components = components.into_iter().chain([(
        https,
        &[
            "proxy: 10.0.2.2:18443 answered",
            "proxy: 10.0.2.2:18445: ErrorCode::TlsCertificateError",
        ][..],
    )]);
    for (cmd, wants) in components {
        let out = ssh(&cmd)?;
        if let Some(missing) = wants.iter().find(|w| !out.contains(*w)) {
            return Err(format!("aot: component: {cmd}: no {missing:?} in {out:?}"));
        }
    }
    println!(
        "aot: components (WASI 0.2): hello, probe2, files (memory, ext2), escape2, netprobe2 (none, TCP, UDP), crash (134/152), hello_http (served, proxy, refused, https): ok"
    );
    // stdin from a pipe or a file reaches the module across `exec` (the tokens of the
    // streams outlive the program replaced until the new one has them: `init::EXEC_DONE`).
    let out = ssh(&format!(
        "echo one two three | {run} {w}/examples/wc.wasm; echo pipe=$?; \
         {run} {w}/examples/wc.wasm < {w}/examples/web.toml; echo file=$?"
    ))?;
    if !out.contains("1       3      14") || !out.contains("pipe=0") || !out.contains("file=0") {
        return Err(format!("aot: stdin across exec: {out:?}"));
    }
    // `run` execs /bin/aot. While the module runs there is one process, `aot`, in
    // `run`'s place (no `run` waiting with its memory); `kill aot` ends it.
    let out = ssh(&format!(
        "{run} --fuel 0 {w}/crash.wasm loop & sleep 1; ps; kill aot; echo killed=$?; sleep 1; ps"
    ))?;
    let (during, after) = out.split_once("killed=").unwrap_or((&out, ""));
    let named = |text: &str, name: &str| {
        text.lines()
            .any(|l| l.split_whitespace().any(|w| w == name))
    };
    if !named(during, "aot")
        || named(during, "run")
        || !after.starts_with('0')
        || named(after, "aot")
    {
        return Err(format!("aot: exec: {out:?}"));
    }
    println!(
        "aot: hello, trap, probe, simd, files, escape, netprobe, crash (134/152), refusals, manifest, regressions, exec: ok"
    );
    wasi::suite()?;
    wasi::suite_p2()?;
    wasi::apps()
}

/// a module loops with no CPU limit while the gateway is pinged; it runs below the
/// other programs (`init::NICE`), so the replies stay within 1 ms. The ten modules run on.
/// the median of 20 replies is judged, not the slowest (see `Step::PingMedian`).
fn loop_ping() -> Result {
    let crash = "/usr/share/wasm/crash.wasm";
    // A module loops (no CPU limit) while the gateway is pinged.
    let (_, out) = ssh_run(
        &[
            "root@127.0.0.1",
            // Started as `wasm` so that `kill wasm` ends it alone (web.wasm runs as `run`).
            &format!("wasm --fuel 0 {crash} loop & ping -c 20 10.0.2.2; kill wasm"),
        ],
        &[],
        None,
    )?;
    let mut times = ping_times(&out);
    times.sort_unstable();
    let (Some(&median), Some(&worst)) = (times.get(times.len() / 2), times.last()) else {
        return Err(format!("ping while a module loops: no reply ({out:?})"));
    };
    if times.len() < 20 || median > 1000 {
        return Err(format!(
            "ping while a module loops: median {median} µs, slowest {worst} µs ({out:?})"
        ));
    }
    println!(
        "crash: ping to the gateway while a module loops: median {median} µs, slowest {worst} µs"
    );
    Ok(())
}

/// while `grab` processes hold all they were given, a new SSH session from the host
/// logs in, opens a file, runs a program and reaches the network.
fn ssh_under_grab() -> Result {
    let (code, out) = ssh_run(
        &[
            "root@127.0.0.1",
            // `/etc/services` is always there (`/etc/hostname` only once `hostname` set it).
            "head -1 /etc/services && hello && fetch -o /root/g http://10.0.2.2:18081/ca.pem && echo under-grab-ok",
        ],
        &[],
        None,
    )?;
    if code != 0 || !out.contains("under-grab-ok") {
        return Err(format!("SSH while grab holds everything: {code} {out:?}"));
    }
    println!("grab: a new SSH session worked while every share was taken");
    Ok(())
}

/// `run hello.wasm` in an SSH session: its output and exit code come back (the earlier goal).
fn wasm_over_ssh() -> Result {
    let (code, out) = ssh_run(
        &["root@127.0.0.1", "run /usr/share/wasm/hello.wasm over-ssh"],
        &[],
        None,
    )?;
    if code != 3 || !out.contains("hello from wasm") || !out.contains("arg 1: over-ssh") {
        return Err(format!("run hello.wasm over SSH: {code} {out:?}"));
    }
    println!("wasm: hello.wasm over SSH, exit code 3");
    Ok(())
}

/// SFTP (scp and sftp from the host), ssh-keygen, /tmp's size.
fn sftp_steps() -> Vec<Step<'static>> {
    vec![
        Step::Send(
            "rm /root/gk /root/gk.pub; ssh-keygen -t ed25519 -f /root/gk -N '' -C seos-key\r",
        ),
        Step::Expect("The key fingerprint is:"),
        Step::Expect("seos-key"),
        Step::Expect("> "),
        Step::Do(&keygen_check),
        // bob's password before the big transfer (and again after it, in sftp_permissions).
        Step::Do(&|| {
            let one = sftp_dir().join("early");
            fs::write(&one, b"early\n").map_err(|e| e.to_string())?;
            let one = one.display().to_string();
            let (code, out) = ssh_tool(
                "scp",
                &["-q", &one, "bob@127.0.0.1:/tmp/early"],
                &[],
                Some("bob-pw"),
            )?;
            println!("bob before the big transfer: {code} {out:?}");
            Ok(())
        }),
        Step::Do(&sftp_big),
        Step::Send("ls -l /root | grep ' big'\r"),
        Step::Expect(" 50331648 "),
        Step::Expect("> "),
        Step::Send("rm /root/big; echo big-gone\r"),
        Step::Expect("big-gone"),
        Step::Do(&sftp_batch),
        Step::Do(&|| {
            if let Err(e) = sftp_permissions() {
                println!("{e}");
                SSH_FAILURES.lock().unwrap().push(e);
            }
            Ok(())
        }),
        // What the checks left in /tmp (2 MiB) goes, for the steps after.
        Step::Send(
            "tail -n 12 /var/log/sshd.log; ls -l /tmp; rm /tmp/one /tmp/three /tmp/early; echo perm-log-end\r",
        ),
        Step::Expect("perm-log-end"),
        Step::Expect("> "),
        Step::Do(&sftp_garbage),
        Step::Send("svc list | grep sshd\r"),
        Step::Expect("sshd       daemon"),
        Step::Expect("> "),
        Step::Send("tail -n 30 /var/log/sshd.log; echo sshd-log-end\r"),
        Step::Expect("sshd-log-end"),
        Step::Expect("> "),
        Step::Do(&ssh_report),
    ]
}

/// the firewall (inbound blocked, then allowed; outbound by uid) and the daemon
/// (`httpd --tls` from `/etc/services`, reached from the guest and from the host's curl,
/// started again after `kill`).
fn firewall_steps() -> Vec<Step<'static>> {
    vec![
        Step::Send("fw list\r"),
        Step::Expect("allow = in tcp port 80"),
        Step::Expect("blocked: "),
        // nc first in the line: it has the keyboard, so Ctrl+C ends it.
        Step::Send("nc -l 81\r"),
        Step::Do(&|| tcp_probe(81, "blocked-probe")),
        Step::Expect("net: fw: blocked in tcp from 10.0.2.2 to port 81"),
        Step::Send("\x03"),
        Step::Expect("> "),
        Step::Send("fw allow in tcp port 82\r"),
        Step::Expect("fw: 6 rules loaded"),
        Step::Send("echo | nc -l 82\r"),
        Step::Do(&|| tcp_probe(82, "allowed-probe")),
        Step::Expect("allowed-probe"),
        Step::Expect("> "),
        Step::Send("fw deny out tcp port 25 uid 0; fw deny out tcp port 26 uid 1001\r"),
        Step::Expect("fw: 8 rules loaded"),
        Step::Send("echo x | nc -w 2 10.0.2.2 25\r"),
        Step::Expect("permission denied"),
        // Another user's rule does not apply to root: the host refuses instead.
        Step::Send("echo x | nc -w 2 10.0.2.2 26\r"),
        Step::Expect("connection refused"),
        Step::Send("fw list | grep 'port 25'\r"),
        Step::Expect("uid 0  (1 hits)"),
        // The daemon: running, reached from here and from the host, back after a kill.
        Step::Send("svc list\r"),
        Step::Expect("httpd      daemon"),
        Step::Send("fetch --cacert /etc/ssl/httpd.pem https://localhost:8443/\r"),
        Step::Expect("Hello from seOS"),
        Step::Send("nc 10.0.2.2 18092 < /etc/ssl/httpd.pem\r"),
        Step::Expect("cert-saved "),
        Step::Expect(" bytes"),
        Step::Do(&https_from_host),
        Step::Send("kill httpd\r"),
        Step::Expect("svcmgr: httpd ended (killed)"),
        Step::Expect("svcmgr: started httpd"),
        // ADR-46: the service manager ends; init starts it again, and the new one
        // takes over the daemons (still running) and supervises them.
        Step::Send("kill svcmgr\r"),
        Step::Expect("svcmgr ended"),
        Step::Expect("svcmgr: took over httpd"),
        Step::Send("svc list\r"),
        Step::Expect("svcmgr     running"),
        Step::Expect("httpd      daemon"),
        Step::Send("kill httpd\r"),
        Step::Expect("svcmgr: httpd ended (killed)"),
        Step::Expect("svcmgr: started httpd"),
        // one restart's backoff does not hold another's. httpd's second crash
        // waits 100 ms; sshd's first starts it again at once, so before httpd.
        Step::Send("kill httpd; kill sshd\r"),
        Step::Expect("httpd ended (killed); starting it again in 100 ms"),
        Step::Expect("svcmgr: started sshd"),
        Step::Expect("svcmgr: started httpd"),
        Step::Send(
            "sleep 1; fetch --cacert /etc/ssl/httpd.pem https://localhost:8443/ | grep Hello\r",
        ),
        Step::Expect("<h1>Hello from seOS</h1>"),
        // a svcmgr that died between a daemon's start and saving its pid (here: its
        // state file gone): the next one adopts its children by program, and starts no second.
        Step::Send("sleep 1; rm /tmp/svcmgr.state; kill svcmgr\r"),
        Step::Expect("svcmgr ended"),
        Step::Expect("svcmgr: took over httpd"),
        Step::Expect("svcmgr: took over sshd"),
        Step::Expect("not saved)"),
        // One httpd: a line "1" (other lines, such as net's, may come between it and the echo).
        Step::Send("ps | grep httpd | wc -l\r"),
        Step::Expect("\r\n1\r\n"),
        Step::Expect("> "),
        Step::Send("ls -l /etc/ssl\r"),
        Step::Expect("-rw------- root"),
        Step::Expect("httpd.key"),
    ]
}

/// `sshd` from the host's OpenSSH: a key, a password, a wrong password, a session on
/// a pseudo-terminal (Ctrl+C reaches it), garbage; IPv6 inside the guest (QEMU cannot forward
/// an IPv6 port of the host).
fn ssh_steps() -> Vec<Step<'static>> {
    vec![
        Step::Send("ptytest\r"),
        Step::Expect("ptytest: shell on tty"),
        Step::Expect("> "),
        Step::Send("svc list\r"),
        Step::Expect("sshd       daemon"),
        Step::Send("cat /etc/ssh/ssh_host_ed25519_key.pub; ls -l /etc/ssh\r"),
        Step::Expect("ssh-ed25519 AAAA"),
        Step::Expect("-rw------- root"),
        ssh_authorize_step(),
        Step::Expect("keys-set"),
        Step::Do(&|| {
            ssh_expect(
                "key",
                &["root@127.0.0.1", "echo hello-from-ssh; id"],
                &[],
                None,
                &["hello-from-ssh", "uid=0(root)"],
            )
        }),
        Step::Do(&|| {
            ssh_expect(
                "password",
                &["root@127.0.0.1", "echo password-ok"],
                &[],
                Some("root-pw"),
                &["password-ok"],
            )
        }),
        Step::Do(
            &|| match ssh_run(&["root@127.0.0.1", "echo no"], &[], Some("wrong")) {
                Ok((code, out)) if code != 0 && !out.contains("no\n") => Ok(()),
                Ok((_, out)) => Err(format!("ssh with a wrong password: {out:?}")),
                Err(e) => Err(e),
            },
        ),
        // The command's exit status reaches the client (sunset patched: docs/deps.md).
        Step::Do(
            &|| match ssh_run(&["root@127.0.0.1", "exit 3"], &[], None) {
                Ok((3, _)) => {
                    println!("ssh exit status: ok");
                    Ok(())
                }
                Ok((code, out)) => Err(format!("ssh 'exit 3' gave {code}: {out:?}")),
                Err(e) => Err(e),
            },
        ),
        Step::Send("cat /var/log/sshd.log; echo sshd-log-end\r"),
        Step::Expect("sshd-log-end"),
        Step::Expect("> "),
        Step::Do(&ssh_report),
        Step::Send("logs | grep 'sshd:'\r"),
        Step::Expect("sshd: failed password for \"root\" from 10.0.2.2"),
        Step::Expect("sshd: root (uid 0) from 10.0.2.2"),
        // A session on a pseudo-terminal: a command, then Ctrl+C ends `sleep`, the shell goes on.
        Step::Do(&|| {
            ssh_expect(
                "pty",
                &["-tt", "root@127.0.0.1"],
                &[
                    "echo pty-ok\r",
                    "sleep 30\r",
                    "\x03",
                    "echo after-ctrl-c\r",
                    "exit\r",
                ],
                None,
                &["pty-ok", "after-ctrl-c"],
            )
        }),
        Step::Do(&ssh_garbage),
        // IPv6: the banner on ::1.
        Step::Send("nc -w 2 ::1 22\r"),
        Step::Expect("SSH-2.0-Sunset"),
        Step::Expect("> "),
        Step::Send("cat /var/log/sshd.log; echo sshd-log-end\r"),
        Step::Expect("sshd-log-end"),
        Step::Expect("> "),
        Step::Do(&ssh_report),
    ]
}

/// TCP connections from the host to the guest's port 80 (through 8080), for
/// `capture` to see; nothing need listen there.
fn host_poke() -> Result {
    std::thread::sleep(Duration::from_millis(1500));
    for _ in 0..3 {
        if let Ok(s) = std::net::TcpStream::connect("127.0.0.1:8080") {
            let _ = s.set_read_timeout(Some(Duration::from_millis(300)));
            let _ = std::io::Read::read(&mut &s, &mut [0u8; 16]);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

/// the capture file from the guest, read by the host's `tcpdump`.
fn check_pcap() -> Result {
    let out = Command::new("tcpdump")
        .args(["-n", "-r"])
        .arg(pcap_file())
        .output()
        .map_err(|e| format!("tcpdump: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let packets = text.lines().filter(|l| l.contains(".80")).count();
    println!(
        "tcpdump -r: {} packets, {packets} on port 80",
        text.lines().count()
    );
    if out.status.success() && packets > 0 {
        Ok(())
    } else {
        Err(format!(
            "tcpdump -r {}: {}{}",
            pcap_file().display(),
            text,
            String::from_utf8_lossy(&out.stderr)
        ))
    }
}

/// the host measures the guest's `netperf -s -p 80` (through 8080).
fn netperf_from_host() -> Result {
    use std::io::{Read, Write};
    std::thread::sleep(Duration::from_secs(1));
    let mut s =
        std::net::TcpStream::connect("127.0.0.1:8080").map_err(|e| format!("port 8080: {e}"))?;
    s.write_all(b"NETPERF tcp 1\n").map_err(|e| e.to_string())?;
    let block = vec![0u8; 64 << 10];
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(1) {
        s.write_all(&block).map_err(|e| e.to_string())?;
    }
    s.shutdown(std::net::Shutdown::Write)
        .map_err(|e| e.to_string())?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    let mut reply = String::new();
    let _ = s.read_to_string(&mut reply);
    println!("netperf from the host: {}", reply.trim());
    if reply.starts_with("RESULT ") {
        Ok(())
    } else {
        Err(format!("netperf -s answered {reply:?}"))
    }
}

/// dig, traceroute, capture (its file read by the host's tcpdump),
/// netperf both ways, and fetch's POST, headers, HEAD, resume, redirects and proxy.
fn diag_steps() -> Vec<Step<'static>> {
    vec![
        // ADR-47: a program that never blocks, with no CPU limit. The shell (with
        // the focus, a step above it) still echoes keys at once, and net answers within 1 ms.
        Step::Send("spin &\r"),
        Step::Expect("> "),
        Step::Echo("echo spinning", 16_000),
        Step::Send("\r"),
        Step::Expect("\nspinning"),
        Step::Send("ping -c 20 10.0.2.2\r"),
        Step::PingMedian(1_000),
        Step::Send("kill spin\r"),
        Step::Expect("> "),
        Step::Online("dig example.com\r", "status: NOERROR"),
        Step::Expect("ANSWER SECTION"),
        // QEMU: 10.0.2.3; VirtualBox: the host's own server.
        Step::Expect(";; SERVER: "),
        Step::Expect("#53"),
        Step::Online("dig example.com MX\r", "IN\tMX\t"),
        Step::Send("dig no-such-name.invalid\r"),
        Step::Expect("status: NXDOMAIN"),
        Step::Send("traceroute -m 3 127.0.0.1\r"),
        Step::Expect(" 1  127.0.0.1  "),
        Step::Expect("> "),
        // QEMU's NAT answers for 8.8.8.8 at hop 1; VirtualBox's shows the real routers.
        Step::Send("traceroute -I -m 2 8.8.8.8\r"),
        Step::Expect("traceroute to 8.8.8.8"),
        Step::Expect(" 1  "),
        Step::Expect(" ms"),
        Step::Expect("> "),
        // Frames the host sends to port 80, as one line each, then into a file for tcpdump.
        Step::Send("capture -c 2 -t 6 tcp port 80\r"),
        Step::Do(&host_poke),
        Step::Expect(".80 [S]"),
        Step::Expect("capture: 2 packets"),
        Step::Send("capture -t 5 -w /root/a.pcap tcp port 80\r"),
        Step::Do(&host_poke),
        Step::Expect("capture: "),
        Step::Send("nc 10.0.2.2 18091 < /root/a.pcap\r"),
        Step::Expect("pcap-saved "),
        Step::Expect(" bytes"),
        Step::Do(&check_pcap),
        Step::Send("netperf -c 10.0.2.2 -p 15001 -t 2\r"),
        Step::Expect("netperf: the server received"),
        Step::Send("netperf -c 10.0.2.2 -u -p 15001 -t 2 -b 5\r"),
        Step::Expect("netperf: the server received"),
        Step::Expect("jitter"),
        Step::Send("netperf -s -p 80\r"),
        Step::Expect("TCP server on port 80"),
        Step::Do(&netperf_from_host),
        Step::Expect(" bytes in "),
        Step::Send("\x03"),
        Step::Expect("> "),
        Step::Send("fetch -d hello http://10.0.2.2:18081/echo\r"),
        Step::Expect("POST /echo x-test=- hello"),
        Step::Send(
            "echo filedata > /root/d; fetch -X PUT -H 'X-Test: yes' -d @/root/d http://10.0.2.2:18081/echo\r",
        ),
        Step::Expect("PUT /echo x-test=yes filedata"),
        Step::Send("fetch -I http://10.0.2.2:18081/bytes/100\r"),
        Step::Expect("Content-Length: 100"),
        Step::Send(
            "fetch -o /root/r http://10.0.2.2:18081/bytes/400; fetch -C - -o /root/r http://10.0.2.2:18081/bytes/1000; ls -l /root | grep ' r'\r",
        ),
        Step::Expect("206 Partial Content (600 bytes)"),
        Step::Expect("     1000  2"),
        Step::Send("fetch -C - -o /root/r http://10.0.2.2:18081/bytes/1000\r"),
        Step::Expect("already complete"),
        Step::Send("fetch -o /root/rd http://10.0.2.2:18081/redirect/19\r"),
        Step::Expect("fetch: HTTP/1.1 200 OK (10 bytes)"),
        Step::Send("fetch -o /root/rd http://10.0.2.2:18081/redirect/20\r"),
        Step::Expect("more than 20 redirects"),
        // Through the proxy: the guest's 127.0.0.1 has no server on 18081, the host's has.
        Step::Send("export http_proxy=10.0.2.2:18082 https_proxy=10.0.2.2:18082\r"),
        Step::Send("fetch -v http://127.0.0.1:18081/bytes/50 > /root/p\r"),
        Step::Expect("via proxy 10.0.2.2:18082"),
        Step::Expect("fetch: HTTP/1.1 200 OK (50 bytes)"),
        Step::Send("fetch --cacert /tmp/ca.pem https://10.0.2.2:18443/bytes/70 > /root/p\r"),
        Step::Expect("fetch: HTTP/1.1 200 OK (70 bytes)"),
        Step::Do(
            &|| match PROXY_USED.load(std::sync::atomic::Ordering::Relaxed) {
                n if n >= 2 => Ok(()),
                n => Err(format!("the test proxy served {n} requests, not 2")),
            },
        ),
        Step::Send("export http_proxy= https_proxy=\r"),
        Step::Expect("> "),
    ]
}

/// the host connects to the guest's `nc -l 80` through port 8080, sends a line and
/// the end of data; the guest's `nc` prints the line and ends.
fn nc_from_host() -> Result {
    use std::io::{Read, Write};
    let mut last = String::new();
    // The NAT accepts at once even if nothing listens in the guest yet: give nc time to start.
    std::thread::sleep(Duration::from_secs(1));
    for _ in 0..50 {
        match std::net::TcpStream::connect("127.0.0.1:8080") {
            Ok(mut s) => {
                s.write_all(b"ping-from-host\n")
                    .map_err(|e| e.to_string())?;
                s.shutdown(std::net::Shutdown::Write)
                    .map_err(|e| e.to_string())?;
                let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                let mut rest = Vec::new();
                let _ = s.read_to_end(&mut rest);
                return Ok(());
            }
            Err(e) => last = e.to_string(),
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(format!("port 8080: {last}"))
}

fn tls_dir() -> PathBuf {
    root().join("target/tls-test")
}

/// The test host's HTTPS servers (`support/tls-test-server.py`) with certificates made
/// now by `openssl`: a test CA (served at http://10.0.2.2:18081/ca.pem), a certificate it signed
/// for 10.0.2.2 (port 18443), one for another name (18444), a self-signed one (18445) and one
/// from another CA (18446). The server ends when xtask does (its stdin closes).
fn tls_server() -> Result {
    use std::io::{BufRead, BufReader};
    static STARTED: std::sync::OnceLock<std::process::ChildStdin> = std::sync::OnceLock::new();
    if STARTED.get().is_some() {
        return Ok(());
    }
    host_server()?;
    let dir = tls_dir();
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    fs::write(
        dir.join("ext.cnf"),
        "[ca]\nbasicConstraints = critical, CA:TRUE\nkeyUsage = critical, keyCertSign, cRLSign\n\
         subjectKeyIdentifier = hash\n\
         [good]\nsubjectAltName = IP:10.0.2.2\nbasicConstraints = CA:FALSE\nextendedKeyUsage = serverAuth\n\
         [wrong]\nsubjectAltName = DNS:wrong.example\nbasicConstraints = CA:FALSE\nextendedKeyUsage = serverAuth\n",
    )
    .map_err(|e| e.to_string())?;
    let openssl = |args: &str| -> Result {
        sh(Command::new("openssl")
            .current_dir(&dir)
            .args(args.split_whitespace())
            .stdout(Stdio::null())
            .stderr(Stdio::null()))
    };
    for ca in ["ca", "otherca"] {
        openssl(&format!(
            "req -x509 -newkey rsa:2048 -nodes -keyout {ca}.key -out {ca}.pem -days 30 \
             -subj /CN=seOS-test-{ca} -config ext.cnf -extensions ca"
        ))?;
    }
    for (name, ca, ext) in [
        ("good", "ca", "good"),
        ("wrong", "ca", "wrong"),
        ("other", "otherca", "good"),
    ] {
        openssl(&format!(
            "req -new -newkey rsa:2048 -nodes -keyout {name}.key -out {name}.csr -subj /CN={name} \
             -config ext.cnf"
        ))?;
        openssl(&format!(
            "x509 -req -in {name}.csr -CA {ca}.pem -CAkey {ca}.key -CAcreateserial -days 30 \
             -out {name}.pem -extfile ext.cnf -extensions {ext}"
        ))?;
    }
    openssl(
        "req -x509 -newkey rsa:2048 -nodes -keyout self.key -out self.pem -days 30 \
         -subj /CN=self -config ext.cnf -extensions good",
    )?;
    let mut child = Command::new("python3")
        .arg(root().join("support/tls-test-server.py"))
        .arg(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("python3: {e}"))?;
    let mut ready = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut ready)
        .map_err(|e| e.to_string())?;
    if !ready.contains("ready") {
        return Err("support/tls-test-server.py did not start".into());
    }
    let _ = STARTED.set(child.stdin.take().unwrap());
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
        Platform::QemuEfi => {
            let disk = image(platform, false, false)?;
            boot_with("m1-first-boot", qemu_efi(&disk), &first)?;
            boot_with("m1-second-boot", qemu_efi(&disk), &second)?;
        }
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
        // VirtualBox's card reports its link only once set up (fixed).
        Step::Expect("eth0: link up"),
        Step::Expect("inet 10.0.2.15/24 (DHCP)"),
        Step::Expect("> "),
        Step::Online("ping -c 5 8.8.8.8\r", "reply from 8.8.8.8"),
        Step::Expect("ping statistics"),
        Step::Expect("> "),
        Step::Online(
            "fetch http://example.com | grep title\r",
            "<title>Example Domain</title>",
        ),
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

/// The target a test drives (its USB keyboard and tablet through the host).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    Qemu,
    Vbox,
}

impl Target {
    fn name(self) -> &'static str {
        match self {
            Target::Qemu => "qemu",
            Target::Vbox => "vbox",
        }
    }
}

fn leak(f: impl Fn() -> Result + 'static) -> Step<'static> {
    Step::Do(Box::leak(Box::new(f)))
}

fn pause(ms: u64) -> Step<'static> {
    leak(move || {
        thread::sleep(Duration::from_millis(ms));
        Ok(())
    })
}

/// QEMU's absolute pointer at screen pixel (x, y) of the 1920 x 1080 screen.
fn qemu_at(x: u32, y: u32) -> String {
    format!(
        r#"[{{"type":"abs","data":{{"axis":"x","value":{}}}}},{{"type":"abs","data":{{"axis":"y","value":{}}}}}]"#,
        (x * 32767).div_ceil(1919),
        (y * 32767).div_ceil(1079)
    )
}

fn qemu_button(down: bool) -> String {
    format!(r#"[{{"type":"btn","data":{{"down":{down},"button":"left"}}}}]"#)
}

/// A left click at screen pixel (x, y).
fn click(t: Target, x: u32, y: u32) -> Step<'static> {
    leak(move || {
        match t {
            Target::Qemu => {
                qemu_input(&qemu_at(x, y))?;
                qemu_input(&qemu_button(true))?;
                qemu_input(&qemu_button(false))?;
            }
            Target::Vbox => {
                let (x, y) = (x as i32, y as i32);
                vbox_mouse(x, y, 0, 0)?;
                vbox_mouse(x, y, 0, 1)?;
                vbox_mouse(x, y, 0, 0)?;
            }
        }
        thread::sleep(Duration::from_millis(300));
        Ok(())
    })
}

/// A left drag through `points` (screen pixels).
fn drag(t: Target, points: &'static [(u32, u32)]) -> Step<'static> {
    leak(move || {
        let (x0, y0) = points[0];
        match t {
            Target::Qemu => {
                qemu_input(&qemu_at(x0, y0))?;
                qemu_input(&qemu_button(true))?;
                for &(x, y) in &points[1..] {
                    qemu_input(&qemu_at(x, y))?;
                    thread::sleep(Duration::from_millis(20));
                }
                qemu_input(&qemu_button(false))?;
            }
            Target::Vbox => {
                vbox_mouse(x0 as i32, y0 as i32, 0, 1)?;
                for &(x, y) in &points[1..] {
                    vbox_mouse(x as i32, y as i32, 0, 1)?;
                }
                let &(x, y) = points.last().unwrap();
                vbox_mouse(x as i32, y as i32, 0, 0)?;
            }
        }
        thread::sleep(Duration::from_millis(300));
        Ok(())
    })
}

/// QEMU key codes for one character of a test's typing.
fn qcodes(c: char) -> Vec<String> {
    let shifted = |k: &str| vec!["shift".into(), k.into()];
    match c {
        ' ' => vec!["spc".into()],
        '\n' => vec!["ret".into()],
        '-' => vec!["minus".into()],
        '.' => vec!["dot".into()],
        '/' => vec!["slash".into()],
        '>' => shifted("dot"),
        '|' => shifted("backslash"),
        c if c.is_ascii_uppercase() => shifted(&c.to_ascii_lowercase().to_string()),
        c => vec![c.to_string()],
    }
}

/// Types `text` on the USB keyboard ('\n' is Enter).
fn type_text(t: Target, text: &'static str) -> Step<'static> {
    leak(move || {
        match t {
            Target::Qemu => {
                for c in text.chars() {
                    let keys: Vec<String> = qcodes(c)
                        .iter()
                        .map(|k| format!(r#"{{"type":"qcode","data":"{k}"}}"#))
                        .collect();
                    qmp(&format!(
                        r#"{{"execute":"send-key","arguments":{{"keys":[{}]}}}}"#,
                        keys.join(",")
                    ))?;
                    thread::sleep(Duration::from_millis(30));
                }
            }
            Target::Vbox => {
                for (k, part) in text.split('\n').enumerate() {
                    if k > 0 {
                        vbox(&["controlvm", VM, "keyboardputscancode", "1c", "9c"])?;
                    }
                    if !part.is_empty() {
                        vbox(&["controlvm", VM, "keyboardputstring", part])?;
                    }
                }
            }
        }
        thread::sleep(Duration::from_millis(300));
        Ok(())
    })
}

/// A key on the USB keyboard: "end" or "up".
fn key(t: Target, name: &'static str) -> Step<'static> {
    leak(move || {
        match t {
            Target::Qemu => qmp(&format!(
                r#"{{"execute":"send-key","arguments":{{"keys":[{{"type":"qcode","data":"{name}"}}]}}}}"#
            ))?,
            Target::Vbox => {
                let codes: &[&str] = match name {
                    "end" => &["e0", "4f", "e0", "cf"],
                    _ => &["e0", "48", "e0", "c8"],
                };
                let mut args = vec!["controlvm", VM, "keyboardputscancode"];
                args.extend_from_slice(codes);
                vbox(&args)?
            }
        }
        thread::sleep(Duration::from_millis(300));
        Ok(())
    })
}

/// Ctrl+S on the USB keyboard.
fn ctrl_s(t: Target) -> Step<'static> {
    leak(move || {
        match t {
            Target::Qemu => qmp(
                r#"{"execute":"send-key","arguments":{"keys":[{"type":"qcode","data":"ctrl"},{"type":"qcode","data":"s"}]}}"#,
            )?,
            Target::Vbox => vbox(&[
                "controlvm",
                VM,
                "keyboardputscancode",
                "1d",
                "1f",
                "9f",
                "9d",
            ])?,
        }
        thread::sleep(Duration::from_millis(300));
        Ok(())
    })
}

/// Opens menu entry `i` of the desktop (`/etc/apps`: Terminal, Text Editor, File Manager,
/// System Info, Paint): the menu button, then the entry (30 px rows above the taskbar).
fn open_app(t: Target, i: u32) -> Vec<Step<'static>> {
    vec![click(t, 60, 1063), click(t, 100, 905 + 30 * i), pause(700)]
}

/// The serial shell shows what a file holds.
fn check_file(path: &'static str, want: &'static str) -> Vec<Step<'static>> {
    let cmd: &'static str = Box::leak(format!("cat {path}\r").into_boxed_str());
    vec![Step::Poll(cmd, want), Step::Expect("> ")]
}

/// headless builds run `usb` too; keys typed on the VM's USB keyboard reach the
/// console's shell (no screen: `ui` gives them to the console).
fn headless_usb_steps(t: Target) -> Vec<Step<'static>> {
    let mut steps = vec![type_text(t, "id > /tmp/k1\n")];
    steps.extend(check_file("/tmp/k1", "uid=0(root)"));
    steps
}

/// `usb` started again by `svc restart`, then after a crash (`kill`,
/// test builds); each time the keyboard types and the pointer moves again (`point`, read by
/// `input-demo` as `seen`), within 2 s (`check_usb_ready`).
fn usb_restart_steps(
    t: Target,
    point: [Step<'static>; 2],
    seen: [&'static str; 2],
) -> Vec<Step<'static>> {
    let rounds = [
        (
            "svc restart usb\r",
            "usb restarted",
            "id > /tmp/k5\n",
            "/tmp/k5",
        ),
        (
            "kill usb\r",
            "usb started again",
            "id > /tmp/k6\n",
            "/tmp/k6",
        ),
    ];
    let mut steps = Vec::new();
    for ((cmd, done, typed, file), (point, seen)) in
        rounds.into_iter().zip(point.into_iter().zip(seen))
    {
        steps.extend([
            Step::Send(cmd),
            Step::Expect(done),
            Step::Expect("usb: USB keyboard on port"),
            // The prompt came before usb's lines: typing goes on at once.
            Step::Expect("usb: ready in"),
            type_text(t, typed),
        ]);
        steps.extend(check_file(file, "uid=0(root)"));
        steps.extend([
            Step::Send("input-demo 1\r"),
            Step::Expect("input-demo: move the mouse"),
            point,
            Step::Expect(seen),
            Step::Expect("> "),
        ]);
    }
    steps
}

/// Every `usb: ready in N ms` (at boot, and after each restart) is within 2 s.
fn check_usb_ready(out: &str) -> Result {
    let times: Vec<u64> = out
        .split("usb: ready in ")
        .skip(1)
        .filter_map(|r| r.split(' ').next()?.parse().ok())
        .collect();
    let worst = times
        .iter()
        .copied()
        .max()
        .ok_or("no `usb: ready in` line")?;
    println!("METRIC usb_ready_ms={worst} ({} starts)", times.len());
    if worst > 2000 {
        return Err(format!(
            "usb took {worst} ms to be ready (limit 2000): {times:?}"
        ));
    }
    Ok(())
}

/// it on QEMU: typing on the USB keyboard into a Terminal window (key repeat,
/// unplugging), the tablet through QMP; then the desktop (`desktop_steps`).
fn qemu_usb_steps() -> Vec<Step<'static>> {
    let t = Target::Qemu;
    let mut steps = open_app(t, 0);
    steps.push(type_text(t, "id > /tmp/k1\n"));
    steps.extend(check_file("/tmp/k1", "uid=0(root)"));
    // Held 800 ms: the first repeat after 500 ms, then 30 a second.
    steps.extend([
        type_text(t, "echo Usb-"),
        leak(|| qmp(r#"{"execute":"send-key","arguments":{"keys":[{"type":"qcode","data":"a"}],"hold-time":800}}"#)),
        // The key is still held: type on once it is up.
        pause(1200),
        type_text(t, " > /tmp/k2\n"),
    ]);
    steps.extend(check_file("/tmp/k2", "Usb-aaaaa"));
    // unplug the keyboard and plug it back; it works again.
    steps.extend([
        monitor("device_del kbd"),
        Step::Expect("usb: USB device on port 5 unplugged"),
        monitor("device_add usb-kbd,id=kbd"),
        Step::Expect("usb: USB keyboard on port"),
        Step::Expect("every 8 ms)"),
        type_text(t, "id > /tmp/k3\n"),
    ]);
    steps.extend(check_file("/tmp/k3", "uid=0(root)"));
    // Absolute motion through QMP (0..32767 per axis), scaled by `ui` to the 1920 x 1080
    // screen: 16384 -> 959, 8192 -> 269. Then a click and a scroll at the same place.
    steps.extend([
        Step::Send("input-demo 4\r"),
        Step::Expect("input-demo: move the mouse"),
        input(r#"[{"type":"abs","data":{"axis":"x","value":16384}},{"type":"abs","data":{"axis":"y","value":8192}}]"#),
        Step::Expect("mouse x=959 y=269 buttons=0 wheel=0"),
        monitor("mouse_button 1"),
        monitor("mouse_button 0"),
        Step::Expect("x=959 y=269 buttons=1"),
        Step::Expect("x=959 y=269 buttons=0"),
        input(r#"[{"type":"btn","data":{"down":true,"button":"wheel-up"}},{"type":"btn","data":{"down":false,"button":"wheel-up"}}]"#),
        Step::Expect("x=959 y=269 buttons=0 wheel=1"),
        Step::Expect("> "),
    ]);
    // 16384 * 1919 / 32767 = 959; 8192 -> 479 and 269; 24576 -> 1439 and 809.
    steps.extend(usb_restart_steps(
        t,
        [
            input(r#"[{"type":"abs","data":{"axis":"x","value":8192}},{"type":"abs","data":{"axis":"y","value":16384}}]"#),
            input(r#"[{"type":"abs","data":{"axis":"x","value":24576}},{"type":"abs","data":{"axis":"y","value":24576}}]"#),
        ],
        ["x=479 y=539", "x=1439 y=809"],
    ));
    let at = |x: u32, y: u32| -> &'static str { Box::leak(qemu_at(x, y).into_boxed_str()) };
    let stroke = vec![
        input(at(760, 440)),
        input(r#"[{"type":"btn","data":{"down":true,"button":"left"}}]"#),
        input(at(860, 490)),
        input(at(960, 590)),
        input(at(1160, 640)),
        input(r#"[{"type":"btn","data":{"down":false,"button":"left"}}]"#),
    ];
    steps.extend(desktop_steps(t, stroke));
    steps
}

/// earlier on either target, logged in as root with a Terminal window open:
/// the screen with `paint-demo` (drawn on with `stroke`, (760, 440) to (1160, 640)); the
/// Text Editor saving a file; File Manager and System Info opened (RAM measured with the
/// four windows); a program that ignores closing ended from its window; logging out and
/// in again. Screens are compared with `tests/screens`.
fn desktop_steps(t: Target, stroke: Vec<Step<'static>>) -> Vec<Step<'static>> {
    let p = t.name();
    let mut steps = vec![
        screen(p, "terminal"),
        Step::Send("paint-demo\r"),
        Step::Expect("paint-demo: ready (600 x 400)"),
    ];
    steps.extend(stroke);
    steps.extend([
        Step::Expect("paint-demo: stroke of"),
        screen(p, "paint"),
        Step::Send("\x03"),
        Step::Expect("> "),
    ]);
    // write and save a file in the Text Editor (Ctrl+S asks for its name).
    steps.extend(open_app(t, 1));
    steps.extend([
        type_text(t, "xin chao seOS\n"),
        ctrl_s(t),
        type_text(t, "ghichu.txt\n"),
    ]);
    steps.extend(check_file("/root/ghichu.txt", "xin chao seOS"));
    steps.extend(open_app(t, 2));
    steps.push(screen(p, "files"));
    // The the demo: `hang` never reads its events (fourth window, at (200, 168)); System
    // Info (fifth, at (240, 204)) ends it: the last row but one (rows by pid; System Info is
    // the newest), then its button.
    // README budget: Terminal, Editor and File Manager open, ≤ 64 MB used. (Before `hang`,
    // which keeps the serial shell waiting.)
    steps.extend([
        Step::Send("echo DESKTOP_RAM; free\r"),
        Step::Expect("DESKTOP_RAM"),
        Step::Expect(" KiB"),
        Step::Expect("> "),
        Step::Send("hang\r"),
        pause(1000),
    ]);
    steps.extend(open_app(t, 3));
    // With 5 windows, dragging one draws at 60 frames a second or better (`window_move_us`,
    // checked by `check_window_moves`): System Info around the screen and back.
    const AROUND: &[(u32, u32)] = &[
        (500, 190),
        (700, 300),
        (900, 450),
        (1100, 600),
        (800, 400),
        (500, 190),
    ];
    steps.extend([
        drag(t, AROUND),
        key(t, "end"),
        key(t, "up"),
        click(t, 868, 717),
        Step::Expect("> "),
    ]);
    // a program that ignores closing: × asks, 3 s later × ends it. Placed like
    // System Info (four windows before it), its × is at (525, 190).
    steps.extend([
        Step::Send("hang\r"),
        pause(1000),
        click(t, 525, 190),
        pause(3500),
        click(t, 525, 190),
        Step::Expect("> "),
    ]);
    // a WebAssembly module in a Terminal window (what File Manager does with a
    // `.wasm` file): its output and exit code stay in view. The screen is kept, not compared.
    steps.extend([
        Step::Send("terminal run /usr/share/wasm/hello.wasm desktop &\r"),
        Step::Expect("> "),
        pause(1500),
        snapshot(t, "wasm-terminal"),
    ]);
    // log out from the taskbar; everything of the session ends; log in again.
    steps.extend([
        click(t, 1870, 1063),
        click(t, 1750, 965),
        Step::Expect("login: "),
        // The login screen, kept for the user guide (`docs/user-guide/images/login.png`).
        pause(800),
        snapshot(t, "login"),
        Step::Send("root\r"),
        Step::Expect("Password: "),
        Step::Send("root-pw\r"),
        Step::Expect("/root> "),
    ]);
    steps
}

/// every step of the window drags in the log drew within a 60 fps frame.
fn check_window_moves(out: &str) -> Result {
    let moves: Vec<u64> = metrics(out)
        .into_iter()
        .filter(|(k, _)| k == "window_move_us")
        .map(|(_, v)| v)
        .collect();
    let worst = *moves.iter().max().ok_or("no window_move_us in the log")?;
    println!(
        "METRIC window_move_max_us={worst} ({} moves, budget 16666)",
        moves.len()
    );
    if worst > 16_666 {
        return Err(format!(
            "moving a window took {worst} us: under 60 frames a second"
        ));
    }
    Ok(())
}

/// README budget: RAM used with Terminal, Editor and File Manager open, at most 64 MB.
fn check_desktop_ram(out: &str) -> Result {
    let bytes = desktop_ram(out).ok_or("no DESKTOP_RAM measurement in the log")?;
    println!("METRIC desktop_ram_bytes={bytes} (budget 64 MiB)");
    if bytes > 64 << 20 {
        return Err(format!(
            "{} KiB used with the desktop: over 64 MiB",
            bytes >> 10
        ));
    }
    Ok(())
}

/// The RAM used with the desktop's windows open (`DESKTOP_RAM`, then `free`), in bytes.
fn desktop_ram(out: &str) -> Option<u64> {
    free_after(out, "DESKTOP_RAM").map(|(used, _)| used << 10)
}

/// `free`'s used and free KiB after the line `mark` (printed by `echo mark; free`).
fn free_after(out: &str, mark: &str) -> Option<(u64, u64)> {
    let after = &out[out
        .find(&format!("{mark}\r\n"))
        .or_else(|| out.find(&format!("{mark}\n")))?..];
    let line = after.lines().find(|l| l.contains("KiB"))?;
    let n: Vec<u64> = line
        .split_whitespace()
        .filter_map(|w| w.parse().ok())
        .collect();
    Some((*n.get(1)?, *n.get(2)?))
}

/// it on VirtualBox: typing into a Terminal window through the VM's USB keyboard
/// (`VBoxManage`), the tablet through VirtualBox's own mouse API; then the desktop.
fn vbox_usb_steps() -> Vec<Step<'static>> {
    let t = Target::Vbox;
    let mut steps = open_app(t, 0);
    steps.push(type_text(t, "id > /tmp/k1\n"));
    steps.extend(check_file("/tmp/k1", "uid=0(root)"));
    // In pixels of the 1920 x 1080 screen (both scalings round down: 319, 239).
    steps.extend([
        Step::Send("input-demo 4\r"),
        Step::Expect("input-demo: move the mouse"),
        pointer(320, 240, 0, 0),
        Step::Expect("x=319 y=239 buttons=0 wheel=0"),
        pointer(320, 240, 0, 1),
        Step::Expect("x=319 y=239 buttons=1"),
        pointer(320, 240, 0, 0),
        Step::Expect("x=319 y=239 buttons=0"),
        pointer(320, 240, -1, 0),
        Step::Expect("x=319 y=239 buttons=0 wheel=1"),
        Step::Expect("> "),
    ]);
    steps.extend(usb_restart_steps(
        t,
        [pointer(640, 480, 0, 0), pointer(960, 540, 0, 0)],
        // VirtualBox's own scaling to the tablet's range moves the point by a pixel or two
        // (640, 480 -> 638, 478): any event shows the pointer works again.
        ["mouse x=", "mouse x="],
    ));
    let stroke = vec![
        pointer(760, 440, 0, 0),
        pointer(760, 440, 0, 1),
        pointer(860, 490, 0, 1),
        pointer(960, 590, 0, 1),
        pointer(1160, 640, 0, 1),
        pointer(1160, 640, 0, 0),
    ];
    steps.extend(desktop_steps(t, stroke));
    steps
}

/// A step that sends one VirtualBox pointer event (`vbox_mouse`).
fn pointer(x: i32, y: i32, dz: i32, buttons: u32) -> Step<'static> {
    Step::Do(Box::leak(Box::new(move || vbox_mouse(x, y, dz, buttons))))
}

/// Sends one absolute pointer event to the running VM. `VBoxManage` has no mouse command, so
/// this goes through the Python API that ships inside VirtualBox (`IMouse`): no new host tool.
/// `x`, `y` are pixels of the VM's screen; `dz` > 0 turns the wheel towards the user.
fn vbox_mouse(x: i32, y: i32, dz: i32, buttons: u32) -> Result {
    // No console: the VM already powered off (a press on "Shut down" ends it before the release).
    vbox_python(&format!(
        "if s.console: s.console.mouse.putMouseEventAbsolute({x}, {y}, {dz}, 0, {buttons})"
    ))
}

/// Runs `code` (with the VM's session in `s`, the manager in `m`) through the Python API that
/// ships inside VirtualBox: no new host tool.
fn vbox_python(code: &str) -> Result {
    // shortcut: VirtualBox's macOS install path; read it from `VBoxManage` if Linux hosts come.
    let app = "/Applications/VirtualBox.app/Contents/MacOS";
    let code = code.replace('\n', "\n    ");
    let script = format!(
        "from vboxapi import VirtualBoxManager\n\
         m = VirtualBoxManager(None, None)\n\
         s = m.getSessionObject()\n\
         m.getVirtualBox().findMachine('{VM}').lockMachine(s, m.constants.LockType_Shared)\n\
         try:\n    {code}\n\
         finally:\n    s.unlockMachine()\n"
    );
    sh(Command::new(root().join(".venv/bin/python3"))
        .args(["-c", &script])
        .env("VBOX_INSTALL_PATH", app)
        .env("VBOX_PROGRAM_PATH", format!("{app}/"))
        .env("VBOX_SDK_PATH", format!("{app}/sdk/"))
        .env(
            "PYTHONPATH",
            format!("{app}/sdk/installer/python/vboxapi/src:{app}/sdk/bindings/xpcom/python:{app}"),
        ))
}

/// The VM's screen as a binary PPM file (VirtualBox's own screenshot of the ramfb).
fn vbox_screenshot(path: &Path) -> Result {
    vbox_python(&format!(
        "d = s.console.display\n\
         w, h, _, _, _, _ = d.getScreenResolution(0)\n\
         px = bytes(d.takeScreenShotToArray(0, w, h, m.constants.BitmapFormat_BGR0))\n\
         rgb = bytearray(w * h * 3)\n\
         rgb[0::3], rgb[1::3], rgb[2::3] = px[2::4], px[1::4], px[0::4]\n\
         open('{}', 'wb').write(b'P6\\n%d %d\\n255\\n' % (w, h) + rgb)",
        path.display()
    ))
}

/// Share of pixels that may differ from the reference screen (the pointer is 0.02 %).
const SCREEN_TOLERANCE: f64 = 0.001;

/// A step comparing the screen with `tests/screens/<platform>-<name>.ppm.gz`.
/// `SEOS_BLESS=1` writes the reference from this run instead.
/// The screen saved as `<platform>-<name>.ppm` in the run's logs, for a look; not compared.
fn snapshot(t: Target, name: &'static str) -> Step<'static> {
    Step::Do(Box::leak(Box::new(move || {
        let shot = log_dir().join(format!("{}-{name}.ppm", t.name()));
        if t == Target::Vbox {
            vbox_screenshot(&shot)
        } else {
            qmp(&format!(
                r#"{{"execute":"screendump","arguments":{{"filename":"{}","format":"ppm"}}}}"#,
                shot.display()
            ))
        }
    })))
}

fn screen(platform: &'static str, name: &'static str) -> Step<'static> {
    Step::Do(Box::leak(Box::new(move || check_screen(platform, name))))
}

fn check_screen(platform: &str, name: &str) -> Result {
    // The guest draws just after printing what the test waited for.
    std::thread::sleep(Duration::from_millis(300));
    fs::create_dir_all(log_dir()).map_err(|e| e.to_string())?;
    let shot = log_dir().join(format!("{platform}-{name}.ppm"));
    if platform == "vbox" {
        vbox_screenshot(&shot)?;
    } else {
        qmp(&format!(
            r#"{{"execute":"screendump","arguments":{{"filename":"{}","format":"ppm"}}}}"#,
            shot.display()
        ))?;
    }
    let reference = root()
        .join("tests/screens")
        .join(format!("{platform}-{name}.ppm.gz"));
    if env::var_os("SEOS_BLESS").is_some() {
        fs::create_dir_all(reference.parent().unwrap()).map_err(|e| e.to_string())?;
        let gz = Command::new("gzip").args(["-9", "-c"]).arg(&shot).output();
        let gz = gz.map_err(|e| format!("gzip: {e}"))?.stdout;
        fs::write(&reference, gz).map_err(|e| e.to_string())?;
        println!(
            "screen {name}: reference written to {}",
            reference.display()
        );
        return Ok(());
    }
    let want = Command::new("gzip").arg("-dc").arg(&reference).output();
    let want = match want {
        Ok(o) if o.status.success() => o.stdout,
        _ => {
            return Err(format!(
                "no reference screen {}: look at {} and run again with SEOS_BLESS=1",
                reference.display(),
                shot.display()
            ));
        }
    };
    let got = fs::read(&shot).map_err(|e| format!("{}: {e}", shot.display()))?;
    let (diff, total) = ppm_diff(&want, &got)?;
    println!("screen {name}: {diff} of {total} pixels differ from the reference");
    if diff as f64 > total as f64 * SCREEN_TOLERANCE {
        return Err(format!(
            "screen {name}: {diff} pixels differ from {} (see {})",
            reference.display(),
            shot.display()
        ));
    }
    Ok(())
}

/// Pixels that differ (any channel by more than 32) between two binary PPM images of the same
/// size, and the pixel count.
fn ppm_diff(a: &[u8], b: &[u8]) -> Result<(usize, usize)> {
    fn parse(p: &[u8]) -> Option<(usize, usize, &[u8])> {
        let mut fields = Vec::new();
        let mut i = 0;
        while fields.len() < 4 {
            while p.get(i)?.is_ascii_whitespace() {
                i += 1;
            }
            let start = i;
            while !p.get(i)?.is_ascii_whitespace() {
                i += 1;
            }
            fields.push(std::str::from_utf8(&p[start..i]).ok()?);
        }
        let (w, h) = (fields[1].parse().ok()?, fields[2].parse().ok()?);
        let px = p.get(i + 1..i + 1 + w * h * 3)?;
        (fields[0] == "P6" && fields[3] == "255").then_some((w, h, px))
    }
    let (Some((wa, ha, pa)), Some((wb, hb, pb))) = (parse(a), parse(b)) else {
        return Err("not a binary PPM image".into());
    };
    if (wa, ha) != (wb, hb) {
        return Err(format!("screen is {wb} x {hb}, the reference {wa} x {ha}"));
    }
    let diff = pa
        .chunks(3)
        .zip(pb.chunks(3))
        .filter(|(x, y)| x.iter().zip(y.iter()).any(|(c, d)| c.abs_diff(*d) > 32))
        .count();
    Ok((diff, wa * ha))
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
    boot_with(log, qemu_test(loader), steps)
}

/// Runs `steps` on the console of the QEMU `cmd` starts (with the test harness's I/O added).
fn boot_with(log: &str, cmd: Command, steps: &[Step]) -> Result<String> {
    let mut child = test_io(cmd)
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
/// While a session runs: whether the Mac itself reaches https://example.com, every 5 s, with
/// the UTC time, into `<log>-host-net.log`. Steps that go out (example.com, 8.8.8.8, NTP)
/// failed while the Mac's own network was down for a minute (curl alongside showed
/// the same seconds); a check after the session came too late to show it.
/// What `host_probe` saw: whether the Mac is online now, and when it last was not (Unix s).
#[derive(Default)]
struct Probe {
    stop: std::sync::atomic::AtomicBool,
    online: std::sync::atomic::AtomicBool,
    down_at: std::sync::atomic::AtomicU64,
}

fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn host_probe(log: &str) -> std::sync::Arc<Probe> {
    let probe = std::sync::Arc::new(Probe::default());
    probe.online.store(true, Ordering::Relaxed);
    let (state, path) = (probe.clone(), log_dir().join(format!("{log}-host-net.log")));
    thread::spawn(move || {
        while !state.stop.load(Ordering::Relaxed) {
            let secs = unix_secs();
            let out = Command::new("curl")
                .args(["-s", "-o", "/dev/null", "-m", "4"])
                .args([
                    "-w",
                    "%{http_code} connect %{time_connect}s",
                    "https://example.com",
                ])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default();
            let ok = out.starts_with("200");
            state.online.store(ok, Ordering::Relaxed);
            if !ok {
                state.down_at.store(secs, Ordering::Relaxed);
            }
            let line = format!(
                "{:02}:{:02}:{:02} UTC {out}\n",
                secs / 3600 % 24,
                secs / 60 % 60,
                secs % 60
            );
            if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&path) {
                let _ = f.write_all(line.as_bytes());
            }
            thread::sleep(Duration::from_secs(5));
        }
    });
    probe
}

fn drive(
    log: &str,
    mut console: impl Read + Send + 'static,
    input: &mut impl Write,
    steps: &[Step],
    alive: &mut dyn FnMut() -> Result,
) -> Result<String> {
    let probe = host_probe(log);
    let (tx, rx) = mpsc::channel();
    // the console as it comes, each line with the host's UTC time: a long run can be
    // followed, and a hang placed in time (`<log>.log` is written only at the end).
    let live = log_dir().join(format!("{log}-live.log"));
    thread::spawn(move || {
        let mut file = fs::create_dir_all(log_dir())
            .and_then(|()| fs::File::create(&live))
            .ok();
        let mut line_start = true;
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = console.read(&mut buf) {
            if let Some(f) = file.as_mut() {
                let mut stamped = Vec::with_capacity(n + 64);
                for &b in &buf[..n] {
                    if line_start {
                        let t = unix_secs() % 86400;
                        let at = format!("{:02}:{:02}:{:02} ", t / 3600, t / 60 % 60, t % 60);
                        stamped.extend_from_slice(at.as_bytes());
                    }
                    stamped.push(b);
                    line_start = b == b'\n';
                }
                let _ = f.write_all(&stamped);
            }
            if tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    // Read at every check: a step may lengthen the session (`chaos` once it is logged in).
    let started = Instant::now();
    // Under TCG the whole session runs several times slower (`tcg_factor`).
    let deadline =
        || started + Duration::from_secs(SESSION_SECS.load(Ordering::Relaxed) * tcg_factor());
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
                let left = deadline().saturating_duration_since(Instant::now());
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
            Step::Online(send, want) => {
                let mut tries = 0;
                'attempt: loop {
                    tries += 1;
                    let started = unix_secs();
                    if let Err(e) = input
                        .write_all(send.as_bytes())
                        .and_then(|()| input.flush())
                    {
                        result = Err(format!("writing to the console: {e}"));
                        break 'steps;
                    }
                    let give_up = Instant::now() + Duration::from_secs(60);
                    loop {
                        if let Some(pos) = out[cursor..].find(want) {
                            cursor += pos + want.len();
                            break 'attempt;
                        }
                        let now = Instant::now();
                        if now >= deadline() {
                            result = Err(format!("timed out waiting for {want:?}"));
                            break 'steps;
                        }
                        if now >= give_up {
                            let mac_down = probe.down_at.load(Ordering::Relaxed) >= started;
                            if !mac_down || tries == 3 {
                                result = Err(format!(
                                    "no {want:?} within a minute ({})",
                                    if mac_down {
                                        "the Mac was offline at each of 3 tries"
                                    } else {
                                        "the Mac stayed online"
                                    }
                                ));
                                break 'steps;
                            }
                            out.push_str("\n[xtask: the Mac was offline; trying again]\n");
                            let back = Instant::now() + Duration::from_secs(180);
                            while !probe.online.load(Ordering::Relaxed) && Instant::now() < back {
                                thread::sleep(Duration::from_secs(1));
                            }
                            continue 'attempt;
                        }
                        if let Ok(chunk) = rx.recv_timeout(Duration::from_secs(1)) {
                            take(&mut out, chunk);
                        }
                    }
                }
            }
            Step::Poll(send, want) => {
                let give_up = Instant::now() + Duration::from_secs(5);
                loop {
                    if let Err(e) = input
                        .write_all(send.as_bytes())
                        .and_then(|()| input.flush())
                    {
                        result = Err(format!("writing to the console: {e}"));
                        break 'steps;
                    }
                    let next = Instant::now() + Duration::from_millis(250);
                    while Instant::now() < next {
                        if let Ok(chunk) = rx.recv_timeout(Duration::from_millis(50)) {
                            take(&mut out, chunk);
                        }
                    }
                    if let Some(pos) = out[cursor..].find(want) {
                        cursor += pos + want.len();
                        break;
                    }
                    if Instant::now() >= give_up.min(deadline()) {
                        result = Err(format!("no {want:?} within 5 s of sending {send:?}"));
                        break 'steps;
                    }
                }
            }
            Step::Echo(text, limit) => {
                // What came already is not an echo.
                while let Ok(chunk) = rx.try_recv() {
                    take(&mut out, chunk);
                }
                cursor = out.len();
                let mut worst = Duration::ZERO;
                for c in text.chars() {
                    let t0 = Instant::now();
                    let mut key = [0u8; 4];
                    if let Err(e) = input
                        .write_all(c.encode_utf8(&mut key).as_bytes())
                        .and_then(|()| input.flush())
                    {
                        result = Err(format!("writing to the console: {e}"));
                        break 'steps;
                    }
                    while !out[cursor..].contains(c) {
                        match rx.recv_timeout(Duration::from_secs(5)) {
                            Ok(chunk) => take(&mut out, chunk),
                            Err(_) => {
                                result = Err(format!("key {c:?} not echoed within 5 s"));
                                break 'steps;
                            }
                        }
                    }
                    worst = worst.max(t0.elapsed());
                    cursor = out.len();
                }
                let us = worst.as_micros() as u64;
                let limit = limit * tcg_factor();
                out.push_str(&format!(
                    "\n[xtask] METRIC key_echo_us={us} (limit {limit})\n"
                ));
                if us > limit {
                    result = Err(format!("a key took {us} µs to be echoed (limit {limit})"));
                    break 'steps;
                }
            }
            Step::PingMedian(limit) => {
                const LINE: &str = "round trip min/avg/max = ";
                let start = cursor;
                let end = loop {
                    if let Some(pos) = out[cursor..].find(LINE) {
                        break cursor + pos;
                    }
                    match rx.recv_timeout(Duration::from_secs(30)) {
                        Ok(chunk) => take(&mut out, chunk),
                        Err(_) => {
                            result = Err("no ping summary within 30 s".into());
                            break 'steps;
                        }
                    }
                };
                cursor = end + LINE.len();
                let mut times = ping_times(&out[start..end]);
                times.sort_unstable();
                let (Some(&median), Some(&slowest)) = (times.get(times.len() / 2), times.last())
                else {
                    result = Err("ping: no reply".into());
                    break 'steps;
                };
                println!(
                    "[xtask] METRIC ping_busy_median_us={median} (slowest {slowest} µs of {} replies)",
                    times.len()
                );
                let limit = limit * tcg_factor();
                if median > limit {
                    result = Err(format!(
                        "ping's median reply took {median} µs (limit {limit}; slowest {slowest} µs)"
                    ));
                    break 'steps;
                }
            }
            Step::Expect(want) => {
                let mut heard = Instant::now();
                loop {
                    if let Some(pos) = out[cursor..].find(want) {
                        cursor += pos + want.len();
                        break;
                    }
                    // Only new text can hold a match from now on: keep the search linear when a
                    // program floods the console (the `ui` fuzzer).
                    let mut from = out.len().saturating_sub(want.len()).max(cursor);
                    while !out.is_char_boundary(from) {
                        from -= 1;
                    }
                    cursor = from;
                    let left = deadline().saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        result = Err(format!(
                            "timed out waiting for {want:?} (the session's {} s limit)",
                            SESSION_SECS.load(Ordering::Relaxed) * tcg_factor()
                        ));
                        break 'steps;
                    }
                    match rx.recv_timeout(left.min(Duration::from_secs(1))) {
                        Ok(chunk) => {
                            heard = Instant::now();
                            take(&mut out, chunk)
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if let Err(e) = alive() {
                                result = Err(e);
                                break 'steps;
                            }
                            let quiet = QUIET_SECS.load(Ordering::Relaxed);
                            if quiet > 0 && heard.elapsed().as_secs() >= quiet {
                                let console = out.clone();
                                let mut seen =
                                    hang_capture(log, &console, &rx, &mut |c| take(&mut out, c));
                                // From outside the stuck console: every process, then fs and net alone.
                                for c in ["ps", "ls /tmp", "ping -c 1 10.0.2.2"] {
                                    let o = ssh_run(&["root@127.0.0.1", c], &[], Some("root-pw"))
                                        .map_or_else(|e| e, |(_, o)| o);
                                    seen.push_str(&format!("$ {c}\n{o}\n"));
                                }
                                // Kill the stuck programs (not the session's own): what the waiting one
                                // then prints names the step that hung.
                                let session =
                                    ["ps", "shell", "session", "sshd", "httpd", "soak", "login"];
                                for line in seen.clone().lines() {
                                    let f: Vec<&str> = line.split_whitespace().collect();
                                    if let [pid, "running", _, _, name] = f[..]
                                        && !session.contains(&name)
                                    {
                                        let c = format!("kill {pid}");
                                        let o =
                                            ssh_run(&["root@127.0.0.1", &c], &[], Some("root-pw"))
                                                .map_or_else(|e| e, |(_, o)| o);
                                        seen.push_str(&format!("$ {c} ({name})\n{o}\n"));
                                    }
                                }
                                let until = Instant::now() + Duration::from_secs(30);
                                while let Ok(chunk) =
                                    rx.recv_timeout(until.saturating_duration_since(Instant::now()))
                                {
                                    take(&mut out, chunk);
                                }
                                result = Err(format!(
                                    "the console was silent for {quiet} s while waiting for {want:?}; over ssh:\n{seen}"
                                ));
                                break 'steps;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            result = Err(format!("console closed while waiting for {want:?}"));
                            break 'steps;
                        }
                    }
                }
            }
        }
    }
    let path = log_dir().join(format!("{log}.log"));
    let mut text = out.clone();
    probe.stop.store(true, Ordering::Relaxed);
    let result =
        result.map_err(|e| format!("{e} (the Mac's own network, every 5 s: {log}-host-net.log)"));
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

/// a silent console, seen first without touching the guest. `sample` shows where
/// QEMU's threads are (a vCPU thread asleep in its WFI wait while a guest deadline has passed
/// is a missed timer interrupt); its full output goes to `<log>-qemu-sample.txt`. Then the
/// monitor reads the vCPU's registers, which takes the vCPU out of its wait: whether the
/// console moves in the next 10 s says if that alone freed the guest. Only then ssh (its
/// packets are interrupts, which freed every hang so far).
fn hang_capture(
    log: &str,
    console: &str,
    rx: &mpsc::Receiver<Vec<u8>>,
    take: &mut dyn FnMut(Vec<u8>),
) -> String {
    let mut seen = black_box(log, console);
    let pid = Command::new("pgrep")
        .args(["-n", "qemu-system-aarch64"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    match pid {
        Some(pid) => {
            let file = log_dir().join(format!("{log}-qemu-sample.txt"));
            // The system one: a Python package may put its own `sample` first on PATH.
            let r = Command::new("/usr/bin/sample")
                .args([pid.as_str(), "3", "-file"])
                .arg(&file)
                .output();
            let text = fs::read_to_string(&file).unwrap_or_default();
            // Where the vCPU thread was. QEMU 11.1 lets Hypervisor.framework wait out a WFI
            // (`Hv::Vcpu::run` -> `wait_for_interrupt`; a sample of an idle guest);
            // older QEMUs wait in `hvf_wfi`.
            let found: Vec<&str> = [
                "Hv::Vcpu::run",
                "wait_for_interrupt",
                "hvf_wfi",
                "hvf_wait_for_ipi",
            ]
            .into_iter()
            .filter(|f| text.contains(f))
            .collect();
            seen.push_str(&format!(
                "$ sample {pid} 3 ({}): frames seen: {found:?}; full: {}\n",
                r.map_or_else(|e| e.to_string(), |o| o.status.to_string()),
                file.display()
            ));
        }
        None => seen.push_str("no qemu-system-aarch64 to sample\n"),
    }
    // The monitor echoes each typed key with cursor moves: keep its answer only.
    let regs = qemu_monitor_text("info registers")
        .unwrap_or_else(|e| e)
        .lines()
        .filter(|l| !l.contains('\x1b') && !l.starts_with("(qemu)"))
        .collect::<Vec<_>>()
        .join("\n");
    seen.push_str(&format!("$ (monitor) info registers\n{regs}\n"));
    // A guest that loops: where, over 2 s (PC and LR; EL0t is a program, EL1h the kernel).
    let mut where_ = String::new();
    for _ in 0..10 {
        thread::sleep(Duration::from_millis(200));
        let r = qemu_monitor_text("info registers").unwrap_or_default();
        let field = |k: &str| {
            r.split_whitespace()
                .find_map(|w| w.strip_prefix(k))
                .unwrap_or("?")
                .to_string()
        };
        let el = if r.contains("EL0t") { "EL0" } else { "EL1" };
        where_.push_str(&format!(" {el} pc {} lr {}\n", field("PC="), field("X30=")));
    }
    seen.push_str(&format!("$ (monitor) 10 samples, 200 ms apart:\n{where_}"));
    // The console's UART (QEMU virt: PL011 at 0x9000000, SPI 1 = INTID 33) and its line in
    // the GIC distributor: a TX interrupt that never comes stalls `ui`'s output. Reading these
    // registers changes nothing (not the data register).
    let mut uart = String::new();
    for (name, addr) in [
        ("UARTFR", 0x0900_0018u64),
        ("UARTCR", 0x0900_0030),
        ("UARTIMSC", 0x0900_0038),
        ("UARTRIS", 0x0900_003c),
        ("UARTMIS", 0x0900_0040),
        ("GICD_ISENABLER1", 0x0800_0104),
        ("GICD_ISPENDR1", 0x0800_0204),
        ("GICD_ISACTIVER1", 0x0800_0304),
    ] {
        let v = qemu_monitor_text(&format!("xp /1wx {addr:#x}")).unwrap_or_else(|e| e);
        let v = v
            .lines()
            .find(|l| l.contains(": 0x"))
            .unwrap_or("?")
            .trim()
            .to_string();
        uart.push_str(&format!(" {name} {v}\n"));
    }
    seen.push_str(&format!(
        "$ (monitor) the console's UART and its interrupt (bit 1 = INTID 33):\n{uart}"
    ));
    let until = Instant::now() + Duration::from_secs(10);
    let mut moved = 0;
    while let Ok(chunk) = rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
        moved += chunk.len();
        take(chunk);
    }
    seen.push_str(&format!(
        "console after the monitor's read, 10 s: {moved} bytes{}\n",
        if moved > 0 {
            " (the read freed the guest)"
        } else {
            ""
        }
    ));
    seen
}

/// Reads guest physical memory through the monitor: `n` 64-bit words from `at`.
fn guest_words(at: u64, n: usize) -> Vec<u64> {
    let text = qemu_monitor_text(&format!("xp /{n}gx {at:#x}")).unwrap_or_default();
    text.lines()
        .filter_map(|l| l.split_once(": "))
        .flat_map(|(_, v)| v.split_whitespace())
        .filter_map(|w| u64::from_str_radix(w.trim_start_matches("0x"), 16).ok())
        .take(n)
        .collect()
}

/// `init`'s black box (`abi::DevPage::black_box`, its address logged at boot): every
/// process's TCB object, as the kernel keeps it (saved registers, thread state, scheduling
/// context), into `<log>-tcbs.txt`. Read while the guest is stuck, before anything wakes it.
fn black_box(log: &str, console: &str) -> String {
    let Some(at) = console.lines().rev().find_map(|l| {
        let rest = l.split("black box at paddr 0x").nth(1)?;
        u64::from_str_radix(rest.split_whitespace().next()?, 16).ok()
    }) else {
        return "no black box address in the console\n".into();
    };
    // `ended` and `ended_next` follow the slots (abi::DevPage).
    let words = guest_words(at, 64 * 3 + 16 * 3 + 1);
    let (slots, rest) = words.split_at(words.len().min(64 * 3));
    let mut ended = String::new();
    if rest.len() == 16 * 3 + 1 {
        let next = rest[48] as usize;
        for k in (0..16.min(next)).rev() {
            let e = &rest[((next - 1 - k) % 16) * 3..][..3];
            let name = String::from_utf8_lossy(&e[0].to_le_bytes())
                .trim_end_matches('\0')
                .to_string();
            ended.push_str(&format!(" {name}({}) {}", e[1], e[2] as i64));
        }
    }
    let words = slots;
    let mut dump = String::new();
    let mut names = Vec::new();
    for (i, slot) in words.chunks(3).enumerate() {
        let [name, pid, tcb] = slot else { continue };
        if *tcb == 0 {
            continue;
        }
        let name = String::from_utf8_lossy(&name.to_le_bytes())
            .trim_end_matches('\0')
            .to_string();
        names.push(format!("{name}({pid})"));
        // The TCB object: its CNode slots, then `tcb_t` (seL4's TCB_OFFSET, 1 KiB on aarch64).
        let t = guest_words(tcb + 1024, 128);
        dump.push_str(&format!("slot {i} {name} pid {pid} tcb {tcb:#x}\n"));
        for (k, w) in t.chunks(4).enumerate() {
            let row: Vec<String> = w.iter().map(|x| format!("{x:016x}")).collect();
            dump.push_str(&format!("  +{:03x}: {}\n", k * 32, row.join(" ")));
        }
    }
    let file = log_dir().join(format!("{log}-tcbs.txt"));
    let _ = fs::write(&file, dump);
    format!(
        "black box at {at:#x}: {} processes ({}); TCBs in {}\nlast ended, oldest first:{ended}\n",
        names.len(),
        names.join(" "),
        file.display()
    )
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
fn demo_steps<'a>(
    typed: &'a str,
    junk: &'a str,
    usb: Vec<Step<'a>>,
    ipv6: Vec<Step<'a>>,
    qemu_net: Vec<Step<'a>>,
) -> Vec<Step<'a>> {
    let mut steps = vec![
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
        // the running system's version (the slot's programs').
        Step::Send("uname\r"),
        Step::Expect("seOS "),
        Step::Expect(" seL4 17.0.0 aarch64"),
        Step::Send("uptime\r"),
        Step::Expect("up 0h"),
        Step::Send("date\r"),
        Step::Expect(" UTC"),
        Step::Send("xyz\r"),
        Step::Expect("command not found: xyz"),
        // PCIe bus 0 enumerated by devices; both VMs have an NVMe disk (        // or an SD card, `--sd`).
        Step::Send("lspci\r"),
        Step::Expect(if sd() { "SD host" } else { "NVMe" }),
        // which mechanism confines DMA.
        Step::Expect("DMA: confined by dmaguard"),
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
        // The whole table first: typing on at once put the next command's echo inside it
        // (headless builds).
        Step::Expect("> "),
        // A crash of fs: init starts it again and reconnects the shell.
        Step::Send("sync\r"),
        Step::Send("fscrash\r"),
        Step::Expect("fs started again"),
        // ADR-52: the system partition has a journal.
        Step::Expect("fs: / is ext3"),
        Step::Send("cat /docs/note.txt\r"),
        Step::Expect("xin chao"),
        Step::Expect("> "),
        // ADR-48: the disk's driver crashes during a write and a read; blk starts
        // again and sends what was in progress again, unseen by the program.
        Step::Send("blkcrash\r"),
        Step::Expect("blk: started again"),
        Step::Expect("blkcrash: 10 MiB written and read back through 2 blk crashes: ok"),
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
        // /bin/aot sorts first, so `cat` comes fourth (aot, bench, capture, cat).
        Step::Send("ls /bin | sort > /home/apps.txt && head -n 5 /home/apps.txt\r"),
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
        // ADR-62: `/bin` is the read-only system slot's; the machine's own programs
        // go to `/usr/local/bin` (on the data partition, in `PATH`).
        Step::Send("cp /home/sample /usr/local/bin/hi && hi one\r"),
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
        // ADR-49: USB pipes are root's only.
        Step::Send("usbtest\r"),
        Step::Expect("usbtest: connect: NotPermitted"),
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
        // the card's driver crashes; init starts it again at once (on VirtualBox,
        // a card left with frames unread held its shared line up and svcmgr never ran).
        // init logs the restart before it answers the kill.
        Step::Send("kill nic; echo kill-code=$?\r"),
        Step::Expect("nic0 started again"),
        Step::Expect("kill-code=0"),
        Step::Send("ping -c 3 10.0.2.2\r"),
        Step::Expect("reply from 10.0.2.2"),
        Step::Expect("> "),
        // ADR-51: the "bad driver". nic0 asks its card to send from a page of
        // init's: dmaguard refuses, init ends nic0 and starts it again, the page is unchanged,
        // and the network works again.
        Step::Send("dmatest\r"),
        Step::Expect("DMA request refused"),
        Step::Expect("nic0 started again"),
        Step::Expect("dmatest: PASS"),
        Step::Expect("> "),
        // the disk's and the USB controller's drivers too. blk sends the requests
        // in progress again; usb finds its devices again.
        Step::Send("dmatest blk\r"),
        Step::Expect("DMA request refused"),
        Step::Expect("blk started again"),
        Step::Expect("dmatest: PASS"),
        Step::Expect("> "),
        Step::Send("dmatest usb\r"),
        Step::Expect("DMA request refused"),
        Step::Expect("usb started again"),
        Step::Expect("dmatest: PASS"),
        Step::Expect("> "),
        Step::Send("SMMU_STEPS"),
        // ADR-63: update bundles are checked before a byte is written.
        Step::Send("update verify /usr/local/share/update-tests/good.upd\r"),
        Step::Expect("seOS 999.0.1-test for qemu, signed and whole"),
        Step::Send("update verify /usr/local/share/update-tests/bad.upd\r"),
        Step::Expect("refused: its contents are not what it signed"),
        // a signed bundle of an older release is refused, nothing written.
        Step::Send("update apply /usr/local/share/update-tests/old.upd\r"),
        Step::Expect("refused: seOS 0.0.1 is older than the running"),
        // a bundle for another kind of machine, even if asked to downgrade.
        Step::Send("update apply --downgrade /usr/local/share/update-tests/foreign.upd\r"),
        Step::Expect("refused: a bundle for vbox; this machine is qemu"),
        Step::Send("update verify /usr/local/share/update-tests/untrusted.upd\r"),
        Step::Expect("refused: signed with a key this system does not trust"),
        Step::Expect("> "),
        // dmaguard itself crashes: it starts again, every driver it guarded starts
        // again with a new window, and the network and the disk work (chaos found init waiting
        // on the new dmaguard while it called init).
        Step::Send("kill dmaguard; sleep 2; ping -c 1 10.0.2.2; cat /etc/fs\r"),
        Step::Expect("dmaguard started again"),
        Step::Expect("reply from 10.0.2.2"),
        Step::Expect("cache_kib="),
        Step::Expect("> "),
        Step::Send("ping -c 3 10.0.2.2\r"),
        Step::Expect("reply from 10.0.2.2"),
        Step::Expect("> "),
        Step::Online("ping -c 6 8.8.8.8\r", "reply from 8.8.8.8"),
        Step::Expect("ping statistics"),
        Step::Expect("> "),
        Step::Online(
            "fetch -o /tmp/example.html http://example.com\r",
            "fetch: HTTP/1.1 200 OK",
        ),
        Step::Send("grep title /tmp/example.html\r"),
        Step::Expect("<title>Example Domain</title>"),
        // the clock from SNTP, and HTTPS.
        Step::Send("HTTPS_STEPS"),
        // diagnostics and fetch like curl.
        Step::Send("DIAG_STEPS"),
        // the firewall, HTTPS server and daemons.
        Step::Send("FW_STEPS"),
        // sshd.
        Step::Send("SSH_STEPS"),
        // SFTP and ssh-keygen.
        Step::Send("SFTP_STEPS"),
        // poll, loopback, the socket API (nettest), and nc both ways with the host.
        Step::Send("nettest\r"),
        Step::Expect("LISTEN"),
        Step::Expect("0.0.0.0:5555"),
        Step::Expect("nettest: PASS"),
        // a web server in the background, fetched through loopback.
        Step::Send("httpd 8000 &\r"),
        Step::Expect("serving /var/www on port 8000"),
        // The status goes to stderr, the page through the pipe: either may come first.
        Step::Send("fetch http://localhost:8000/ | grep Hello\r"),
        Step::Expect("Hello from seOS"),
        Step::Send("IPV6_STEPS"),
        Step::Send("QEMU_NET_STEPS"),
        Step::Send("echo hello-from-seos | nc 10.0.2.2 18090\r"),
        Step::Expect("hello-from-host: hello-from-seos"),
        Step::Send("nc -l 80\r"),
        Step::Do(&nc_from_host),
        Step::Expect("ping-from-host"),
        Step::Expect("> "),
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
        Step::Send("USB_STEPS"),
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
        // svcmgr runs the WebAssembly daemon set before the reboot; when it traps,
        // svcmgr starts it again and it counts on.
        Step::Send("sleep 3; cat /var/lib/beat/count\r"),
        Step::Expect("beats "),
        Step::Expect("> "),
        Step::Send("echo x > /var/lib/beat/crash\r"),
        Step::Expect("svcmgr: beat ended"),
        Step::Expect("starting it again"),
        Step::Send("sleep 3; cat /var/lib/beat/count; svc list | grep beat\r"),
        Step::Expect("beats "),
        Step::Expect("beat "),
        Step::Expect("> "),
        Step::Send("shutdown\r"),
        Step::Expect("Powering off."),
        Step::Off,
    ];
    // the USB keyboard and tablet, as each target can drive them.
    let at = steps
        .iter()
        .position(|s| matches!(s, Step::Send("USB_STEPS")))
        .unwrap();
    steps.splice(at..=at, usb);
    // ADR-59, `--iommu`: dmaguard lets blk's bad NVMe command through on purpose;
    // the SMMU must stop the disk controller, the page stay as it was, and blk start again.
    // NVMe only: the SD driver's bad request starts no transfer for the SMMU to stop.
    let smmu = if IOMMU.load(Ordering::Relaxed) && !sd() {
        vec![
            Step::Send("dmatest smmu\r"),
            Step::Expect("the SMMU blocked it"),
            Step::Expect("blk started again"),
            Step::Expect("dmatest: PASS"),
            Step::Expect("> "),
        ]
    } else {
        Vec::new()
    };
    let at = steps
        .iter()
        .position(|s| matches!(s, Step::Send("SMMU_STEPS")))
        .unwrap();
    steps.splice(at..=at, smmu);
    let at = steps
        .iter()
        .position(|s| matches!(s, Step::Send("HTTPS_STEPS")))
        .unwrap();
    steps.splice(at..=at, https_steps());
    let at = steps
        .iter()
        .position(|s| matches!(s, Step::Send("DIAG_STEPS")))
        .unwrap();
    steps.splice(at..=at, diag_steps());
    let at = steps
        .iter()
        .position(|s| matches!(s, Step::Send("FW_STEPS")))
        .unwrap();
    steps.splice(at..=at, firewall_steps());
    let at = steps
        .iter()
        .position(|s| matches!(s, Step::Send("SSH_STEPS")))
        .unwrap();
    steps.splice(at..=at, ssh_steps());
    let at = steps
        .iter()
        .position(|s| matches!(s, Step::Send("SFTP_STEPS")))
        .unwrap();
    steps.splice(at..=at, sftp_steps().into_iter().chain(wasm_steps()));
    let at = steps
        .iter()
        .position(|s| matches!(s, Step::Send("IPV6_STEPS")))
        .unwrap();
    steps.splice(at..=at, ipv6);
    let at = steps
        .iter()
        .position(|s| matches!(s, Step::Send("QEMU_NET_STEPS")))
        .unwrap();
    steps.splice(at..=at, qemu_net);
    steps
}

/// earlier, on QEMU (its monitor pulls the cable; a UDP port reaches the guest's mDNS): the
/// host name and `.local`, `/etc/hosts`, `ip`, a route added and removed, the cable pulled and
/// plugged back (DHCP again).
fn qemu_net_steps() -> Vec<Step<'static>> {
    vec![
        Step::Send("hostname seos-test\r"),
        Step::Expect("> "),
        Step::Send("hostname; ping -c 1 seos-test.local\r"),
        Step::Expect("seos-test"),
        Step::Expect("reply from"),
        Step::Expect("> "),
        Step::Do(&mdns_from_host),
        Step::Send("echo '10.0.2.2 gateway-host' > /etc/hosts; ping -c 1 gateway-host\r"),
        Step::Expect("reply from 10.0.2.2"),
        Step::Expect("> "),
        Step::Send("rm /etc/hosts; ip addr; ip route; ip neigh\r"),
        Step::Expect("inet 10.0.2.15/24 dynamic"),
        Step::Expect("default via 10.0.2.2 dev eth0"),
        Step::Expect("10.0.2.2 dev eth0 lladdr"),
        Step::Expect("> "),
        Step::Send("ip route add 192.0.2.0/24 via 10.0.2.2; ip route | grep 192.0.2\r"),
        Step::Expect("192.0.2.0/24 via 10.0.2.2 dev eth0"),
        Step::Send("ip route del 192.0.2.0/24 via 10.0.2.2; echo route-gone\r"),
        Step::Expect("route-gone"),
        // the second card, on virtio-mmio, has its own network:
        // its address by DHCP; 10.0.3.2 (the host there) only through it, both ways.
        Step::Send("ip addr\r"),
        Step::Expect("eth1: <UP,LOWER_UP>"),
        Step::Expect("inet 10.0.3.15/24 dynamic"),
        Step::Expect("> "),
        Step::Send(
            "fetch -o /tmp/e1 http://10.0.3.2:18081/bytes/100000; ls -l /tmp/e1; rm /tmp/e1\r",
        ),
        Step::Expect("100000"),
        Step::Expect("> "),
        Step::Do(&ssh_eth1),
        Step::Do(&|| qemu_monitor("set_link n0 off")),
        Step::Expect("net: eth0 link down"),
        Step::Do(&|| qemu_monitor("set_link n0 on")),
        Step::Expect("net: eth0 link up"),
        Step::Expect("via DHCP"),
        Step::Send("hostname seos\r"),
        Step::Expect("> "),
        // ADR-49: USB pipes, with a stand-in class driver and QEMU's USB stick.
        Step::Send("usbtest\r"),
        Step::Expect("usbtest: a HID device's endpoint: Err(NotPermitted)"),
        Step::Expect("usbtest: IN without a command: Err(Stalled)"),
        Step::Expect("usbtest: clear halt: Ok(())"),
        Step::Expect("usbtest: INQUIRY: QEMU QEMU HARDDISK"),
        Step::Expect("status 0"),
        Step::Expect("usbtest: READ(10): 65536 bytes in one transfer, pattern ok"),
        Step::Expect("usbtest: interrupt IN with nothing to send: Err(TimedOut), Err(TimedOut)"),
        Step::Expect("> "),
        // `usbdisk`, the stick's raw blocks: all of it to a file (on the disk: /tmp
        // is 2 MiB of RAM), then a file onto block 2000 and back (the stick's image is made
        // again at the next run).
        Step::Send("usbdisk\r"),
        Step::Expect("QEMU HARDDISK, 1 MiB (2048 blocks of 512 B)"),
        Step::Send("usbdisk read - /root/u1\r"),
        Step::Expect("usbdisk: read 1048576 bytes"),
        Step::Send(
            "echo stick-roundtrip > /root/u2; usbdisk write - /root/u2 2000; usbdisk read - /root/u3 2000 1; grep stick-roundtrip /root/u3; rm /root/u1 /root/u2 /root/u3\r",
        ),
        Step::Expect("usbdisk: wrote 16 bytes"),
        Step::Expect("usbdisk: read 512 bytes"),
        Step::Expect("\nstick-roundtrip\r"),
        Step::Expect("> "),
    ]
}

/// SSH from the host to the guest's eth1 (port 2223, forwarded to its 10.0.3.15:22).
fn ssh_eth1() -> Result {
    let (code, out) = ssh_tool_at(
        "2223",
        "ssh",
        &["root@127.0.0.1", "echo via-eth1"],
        &[],
        None,
    )?;
    if code != 0 || !out.contains("via-eth1") {
        return Err(format!("ssh through eth1: {code} {out:?}"));
    }
    println!("ssh: a session through eth1 (port 2223)");
    Ok(())
}

/// a DNS query from the host to the guest's mDNS responder (UDP 5353 forwarded from
/// 127.0.0.1:15353): `seos-test.local` must answer 10.0.2.15.
fn mdns_from_host() -> Result {
    let s = std::net::UdpSocket::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    s.set_read_timeout(Some(Duration::from_secs(3)))
        .map_err(|e| e.to_string())?;
    // A query: id 0x5e05, no flags, one question: seos-test.local A IN.
    let mut q = vec![0x5e, 0x05, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in ["seos-test", "local"] {
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    q.extend_from_slice(&[0, 0, 1, 0, 1]);
    let mut answer = [0u8; 512];
    for _ in 0..3 {
        s.send_to(&q, "127.0.0.1:15353")
            .map_err(|e| e.to_string())?;
        if let Ok(n) = s.recv(&mut answer) {
            // The answer's id, then 10.0.2.15 somewhere in its records.
            if answer[..2] == [0x5e, 0x05] && answer[..n].windows(4).any(|w| w == [10, 0, 2, 15]) {
                println!("mDNS: seos-test.local answered 10.0.2.15");
                return Ok(());
            }
        }
    }
    Err("mDNS: no answer for seos-test.local".into())
}

/// earlier, on QEMU (its user networking has IPv6 and reaches the host's IPv6 Internet;
/// VirtualBox's NAT has none): addresses, ping over IPv6, fragments, a fetch through fec0::2,
/// example.com over IPv6, and UDP's "port unreachable".
fn ipv6_steps() -> Vec<Step<'static>> {
    vec![
        Step::Send("ifconfig\r"),
        Step::Expect("inet6 fe80::"),
        Step::Expect("inet6 fec0::"),
        Step::Expect("> "),
        Step::Send("ping -6 -c 2 fec0::2\r"),
        Step::Expect("reply from fec0::2: seq=1"),
        Step::Expect("> "),
        Step::Send("ping -c 1 -s 1400 127.0.0.1\r"),
        Step::Expect("reply from 127.0.0.1: seq=1"),
        Step::Expect("> "),
        Step::Send("ping -c 1 -t 64 ::1\r"),
        Step::Expect("reply from ::1: seq=1"),
        Step::Expect("> "),
        Step::Send("fetch -o /tmp/v6 http://[fec0::2]:18081/bytes/100\r"),
        Step::Expect("fetch: HTTP/1.1 200 OK (100 bytes)"),
        // Either family: happy eyeballs takes whichever answers first, which depends on the
        // host's network that day (IPv6 itself is checked above, through fec0::2).
        Step::Online(
            "fetch -v -o /tmp/ex https://example.com\r",
            "fetch: connected to example.com:443 (",
        ),
        Step::Expect("fetch: HTTP/1.1 200 OK"),
        Step::Send("echo x | nc -u -w 2 127.0.0.1 9\r"),
        Step::Expect("nc: read: connection refused"),
    ]
}

/// earlier, as root: the clock set by SNTP, then `fetch https://` against the test host's
/// servers (`tls_server`) and the real Internet. The clock, set wrong on purpose, is set again
/// by restarting `net`.
fn https_steps() -> Vec<Step<'static>> {
    let mut steps = vec![
        // SNTP may still be on its way (VirtualBox): ask again after 1, 2 and 4 s.
        Step::Send("date; sleep 1; date; sleep 2; date; sleep 4; date\r"),
        Step::Expect(" UTC (ntp)"),
        Step::Expect("> "),
        // Then once more: the host's clock is noted at this one (check_clock reads the last).
        Step::Send("date\r"),
        Step::Expect(" UTC (ntp)"),
        Step::Do(&note_clock),
        Step::Send("fetch -o /tmp/ca.pem http://10.0.2.2:18081/ca.pem\r"),
        Step::Expect("fetch: HTTP/1.1 200 OK"),
        Step::Send("fetch --cacert /tmp/ca.pem https://10.0.2.2:18443/bytes/100000 > /tmp/b\r"),
        Step::Expect("fetch: HTTP/1.1 200 OK (100000 bytes)"),
    ];
    // The test CA unknown, a certificate for another name, a self-signed one, another CA's.
    for (cacert, port, want) in [
        ("", 18443, "not from a trusted authority"),
        ("--cacert /tmp/ca.pem ", 18444, "is for another name"),
        (
            "--cacert /tmp/ca.pem ",
            18445,
            "not from a trusted authority",
        ),
        (
            "--cacert /tmp/ca.pem ",
            18446,
            "not from a trusted authority",
        ),
    ] {
        let cmd = format!("fetch {cacert}https://10.0.2.2:{port}/bytes/10\r");
        steps.push(Step::Send(cmd.leak()));
        steps.push(Step::Expect(want));
    }
    steps.extend([
        Step::Online(
            "fetch https://example.com | grep title\r",
            "<title>Example Domain</title>",
        ),
        Step::Online(
            "fetch https://expired.badssl.com/\r",
            "the server's certificate has expired",
        ),
        // The clock by hand: in 2100 the certificate has expired; in 2001 the clock is wrong.
        Step::Send("date -s 4102444800; date\r"),
        Step::Expect("2100-01-01 00:00:0"),
        Step::Expect("(set by hand)"),
        Step::Send("fetch --cacert /tmp/ca.pem https://10.0.2.2:18443/bytes/10\r"),
        Step::Expect("the server's certificate has expired"),
        Step::Send("date -s 1000000000\r"),
        Step::Send("fetch --cacert /tmp/ca.pem https://10.0.2.2:18443/bytes/10\r"),
        Step::Expect("the system clock is wrong"),
        // A restarted net sets the clock again (SNTP).
        Step::Send("svc restart net\r"),
        Step::Expect("net: time from"),
    ]);
    steps
}

/// The host's time when the guest printed its `date` (seconds since the epoch).
static HOST_CLOCK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn note_clock() -> Result {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    HOST_CLOCK.store(now.as_secs(), Ordering::Relaxed);
    Ok(())
}

/// the guest's `date` (set by SNTP) within a second of the host's.
/// `df`'s size of `/` (KiB) matches the size `fs` printed when it mounted it (MiB). /// `df` printed the number of 4 KiB blocks as KiB.
fn check_df(out: &str) -> Result {
    let mounted: u64 = out
        .split("fs: / is ext3 (")
        .nth(1)
        .and_then(|r| r.split(" MiB").next())
        .and_then(|n| n.trim().parse().ok())
        .ok_or("no \"fs: / is ext3\" line")?;
    let df: u64 = out
        .split("MOUNTED ON")
        .nth(1)
        .and_then(|r| r.lines().nth(1))
        .and_then(|l| l.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .ok_or("no df output")?;
    println!("df: / is {df} KiB; fs mounted {mounted} MiB");
    if df / 1024 == mounted || df / 1024 + 1 == mounted {
        Ok(())
    } else {
        Err(format!("df says / is {df} KiB, fs mounted {mounted} MiB"))
    }
}

fn check_clock(out: &str) -> Result {
    let line = out
        .lines()
        .rev()
        .find(|l| l.contains(" UTC (ntp)"))
        .ok_or("no `date` output")?;
    let at = line.find(" UTC (ntp)").unwrap();
    let text = line.get(at.saturating_sub(19)..at).unwrap_or("");
    let n: Vec<u64> = text
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|v| v.parse().ok())
        .collect();
    let [y, mo, d, h, mi, s] = n[..] else {
        return Err(format!("cannot read the date in {line:?}"));
    };
    // Days from the civil date (Howard Hinnant's algorithm).
    let (y, mo) = if mo <= 2 { (y - 1, mo + 12) } else { (y, mo) };
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * (mo - 3) + 2) / 5 + d - 719_469;
    let guest = days * 86_400 + h * 3600 + mi * 60 + s;
    let host = HOST_CLOCK.load(Ordering::Relaxed);
    let skew = guest as i64 - host as i64;
    println!("METRIC clock_skew_seconds {}", skew.unsigned_abs());
    if skew.abs() > 1 {
        return Err(format!("the guest's clock is {skew} s off the host's"));
    }
    Ok(())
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
        // `ui` prints its own lines straight to the UART, maybe after a prompt.
        .filter_map(|l| l.split_once("METRIC ")?.1.split_once('='))
        .filter_map(|(k, v)| Some((k.to_owned(), v.trim().parse().ok()?)))
        .collect()
}

fn test(verbose: bool) -> Result {
    SESSION_SECS.store(DEMO_TIMEOUT.as_secs(), Ordering::Relaxed);
    let loader = build(Platform::Qemu, false, true)?;
    tls_server()?;
    disk_image(&qemu_disk(), None)?;
    let start = Instant::now();
    let (typed, junk) = (typed_input(), junk_input());
    let out = boot(
        "demo",
        &loader,
        &demo_steps(
            &typed,
            &junk,
            // Headless: no desktop; every other step the same.
            if headless() {
                headless_usb_steps(Target::Qemu)
            } else {
                qemu_usb_steps()
            },
            ipv6_steps(),
            qemu_net_steps(),
        ),
    )?;
    if verbose {
        print!("{out}");
    }
    if !headless() {
        check_desktop_ram(&out)?;
        check_window_moves(&out)?;
    }
    check_clock(&out)?;
    check_df(&out)?;
    check_usb_ready(&out)?;
    check_keygen(&out)?;
    println!("boot test: PASS ({:.1}s)", start.elapsed().as_secs_f64());
    // The file written in the demo is on the disk, and the host's fsck finds no error.
    let note = host_check(&qemu_disk(), "/docs/note.txt")?;
    // the `grab` step's memory all came back.
    let (before, after) = (
        host_check(&qemu_disk(), "/root/free-before")?,
        host_check(&qemu_disk(), "/root/free-after")?,
    );
    // `free`'s last column (KiB). Services may have grown their caches meanwhile (fs read and
    // wrote files): a leak of `grab`'s would be its whole take, many MiB.
    let free_kib = |line: &str| -> Option<u64> { line.split_whitespace().nth(4)?.parse().ok() };
    let (Some(b), Some(a)) = (free_kib(&before), free_kib(&after)) else {
        return Err(format!("free before grab {before:?}, after {after:?}"));
    };
    if b.abs_diff(a) > 2048 {
        return Err(format!("grab: {b} KiB free before, {a} KiB after"));
    }
    println!("grab: {b} KiB free before, {a} KiB after");
    if note != "xin chao\n" {
        return Err(format!("/docs/note.txt on the disk holds {note:?}"));
    }
    println!("disk check on the host: PASS (e2fsck clean, /docs/note.txt read back)");

    let press = || qemu_monitor("system_powerdown");
    let steps = power_button_steps(&press);
    boot("power-button", &loader, &steps)?;
    println!("power button test: PASS");

    // a file saved 2 s before the power is cut (the session ends by killing QEMU)
    // is on the disk: fs writes back within a second.
    boot(
        "power-cut",
        &loader,
        &[
            Step::Expect("login: "),
            Step::Send("root\r"),
            Step::Expect("Password: "),
            Step::Send("root-pw\r"),
            Step::Expect("/root> "),
            Step::Send("echo kept > /root/kept.txt; sleep 2; echo saved-before-cut\r"),
            Step::Expect("saved-before-cut"),
            Step::Expect("> "),
        ],
    )?;
    let kept = host_check(&qemu_disk(), "/root/kept.txt")?;
    if kept != "kept\n" {
        return Err(format!(
            "after the power cut, /root/kept.txt holds {kept:?}"
        ));
    }
    println!("power cut test: PASS (a file saved 2 s before is on the disk)");
    power_cut_during_writes(
        &|name, steps| boot(name, &loader, steps).map(drop),
        &|path| host_check(&qemu_disk(), path),
    )?;

    watchdog_tests(&|name, steps| boot(name, &loader, steps).map(drop), true)?;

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

    // The UEFI boot is VirtualBox's path, from an NVMe disk; edk2 boots no SD card here.
    if sd() {
        println!("UEFI boot test: skipped (--sd)");
        return Ok(());
    }
    uefi_test()
}

/// The VirtualBox boot path on QEMU: edk2 starts the EFI elfloader from the GPT disk, and the
/// system comes up with the BARs the firmware assigned. `test`'s last session; alone as
/// `cargo xtask uefi [--assured]`.
fn uefi_test() -> Result {
    let disk = image(Platform::QemuEfi, false, false)?;
    boot_with(
        "uefi",
        qemu_efi(&disk),
        &[
            Step::Expect("UEFI firmware"),
            Step::Expect("ELF-loader started"),
            Step::Expect("seOS login: "),
            // root's first login (a new disk), for `update_tests`' sessions.
            Step::Send("root\r"),
            Step::Expect("Password: "),
            Step::Send("root\r"),
            Step::Expect("New password: "),
            Step::Send("root-pw\r"),
            Step::Expect("Retype new password: "),
            Step::Send("root-pw\r"),
            Step::Expect("Password changed."),
            Step::Expect("/root> "),
            Step::Send("sync\r"),
            Step::Expect("/root> "),
        ],
    )?;
    println!("UEFI boot test: PASS");
    update_tests(
        &|name, steps| boot_with(&format!("uefi-{name}"), qemu_efi(&disk), steps).map(drop),
        &|path| host_check(&disk, path),
    )
}

/// The version `real.upd`, a test disk's own system as a bundle, says it holds: above any
/// release, as `update apply` refuses older ones.
const UPDATE_TEST_VERSION: &str = "999.0.0+update-test";

/// ADR-64: remote updates on a disk booted through the chooser, one session per
/// boot sequence (`session` cuts the power when its steps end):
/// 1. `update apply` writes slot B and restarts; the chooser tries B, `fs` mounts its system,
///    `svcmgr` confirms it a minute later;
/// 2. the same from B back to A;
/// 3. a bundle whose boot image the firmware refuses: the chooser goes back to A, `update
///    status` says the trial failed;
/// 4. the power cut while `update apply` writes slot B: the next boot starts A, and B is
///    shown as not whole; the host's `e2fsck` passes (`check`).
fn update_tests(
    session: &dyn Fn(&str, &[Step]) -> Result,
    check: &dyn Fn(&str) -> Result<String>,
) -> Result {
    SESSION_SECS.fetch_max(400, Ordering::Relaxed);
    let login = [
        Step::Expect("login: "),
        Step::Send("root\r"),
        Step::Expect("Password: "),
        Step::Send("root-pw\r"),
        Step::Expect("/root> "),
    ];
    let apply = "update apply /usr/local/share/update-tests/real.upd\r";
    // Each session ends with a power cut; the host checks the disk after each.
    let checked = |name: &str, steps: &[Step]| -> Result {
        session(name, steps)?;
        check("/etc/fs").map_err(|e| format!("after {name}: {e}"))?;
        Ok(())
    };
    for (name, from, to) in [("update-a-to-b", "A", "B"), ("update-b-to-a", "B", "A")] {
        let leak = |t: String| -> &'static str { Box::leak(t.into_boxed_str()) };
        let mut steps = vec![Step::Expect(leak(format!(
            "seOS chooser: starting slot {from}\r"
        )))];
        steps.extend(login.iter().copied());
        steps.extend([
            Step::Send("update status\r"),
            Step::Expect(leak(format!("slot {from}: seOS "))),
            Step::Expect("/root> "),
            Step::Send(apply),
            Step::Expect(leak(format!(
                "seOS {UPDATE_TEST_VERSION} is signed and whole; writing it to slot {to}"
            ))),
            Step::Expect(leak(format!(
                "slot {to} holds seOS {UPDATE_TEST_VERSION} (written and read back in"
            ))),
            Step::Expect(leak(format!("seOS chooser: starting slot {to} (on trial)"))),
            Step::Expect(leak(format!("fs: /bin, /sbin, /usr from system slot {to}"))),
        ]);
        steps.extend(login.iter().copied());
        steps.extend([
            Step::Expect(leak(format!(
                "svcmgr: slot {to} confirmed: seOS {UPDATE_TEST_VERSION}"
            ))),
            Step::Send("update status\r"),
            Step::Expect(leak(format!(
                "slot {to}: seOS {UPDATE_TEST_VERSION} (running, starts by default)"
            ))),
            Step::Expect("/root> "),
        ]);
        let started = Instant::now();
        checked(name, &steps)?;
        println!(
            "update test, slot {from} to {to}: PASS ({:.0} s: written, read back, tried, confirmed)",
            started.elapsed().as_secs_f64()
        );
    }
    let mut steps = vec![Step::Expect("seOS chooser: starting slot A\r")];
    steps.extend(login.iter().copied());
    steps.extend([
        Step::Send("update apply /usr/local/share/update-tests/good.upd\r"),
        Step::Expect("seOS chooser: starting slot B (on trial)"),
        Step::Expect("seOS chooser: slot B did not start"),
        Step::Expect("seOS chooser: starting slot A\r"),
        Step::Expect("fs: /bin, /sbin, /usr from system slot A"),
    ]);
    steps.extend(login.iter().copied());
    steps.extend([
        Step::Send("update status\r"),
        Step::Expect("slot B: seOS 999.0.1-test (its trial failed)"),
        Step::Expect("/root> "),
    ]);
    checked("update-refused", &steps)?;
    println!("update test, a boot image the firmware refuses: PASS (back on slot A)");
    // The power goes as soon as `update` says it writes: the slot is marked not whole by
    // then, and the writing takes a second or two on QEMU (a later cut finds it done).
    let mut steps = vec![Step::Expect("seOS chooser: starting slot A\r")];
    steps.extend(login.iter().copied());
    steps.extend([Step::Send(apply), Step::Expect("writing it to slot B")]);
    checked("update-power-cut", &steps)?;
    let mut steps = vec![Step::Expect("seOS chooser: starting slot A\r")];
    steps.extend(login.iter().copied());
    steps.extend([
        Step::Send("update status\r"),
        Step::Expect("slot B: empty or partly written"),
        Step::Expect("/root> "),
    ]);
    checked("update-after-cut", &steps)?;
    println!(
        "update test, a power cut while writing slot B: PASS (slot A starts, B not whole, e2fsck clean)"
    );
    Ok(())
}

/// Definition of Done code checks.
/// the edge plan's target demo, automatic. The headless build boots;
/// from the Mac, SSH and `scp` put WebAssembly modules written in Rust, C and Go on it; they
/// run side by side with a web server the Mac's HTTP client reaches; `crash.wasm` fails twice
/// (a trap, an endless loop) and only it ends. IPv4 from the Mac: QEMU cannot forward a host
/// IPv6 port; `sshd` listens on IPv6 too.
fn demo_edge() -> Result {
    let dir = root().join("target/demo-edge");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    // The modules, built on the Mac: Rust (examples/wasm), C (clang, wasi-libc), Go (TinyGo).
    let examples = root().join("examples/wasm");
    sh(cargo()
        .args([
            "build",
            "-q",
            "--release",
            "--target",
            "wasm32-wasip1",
            "--manifest-path",
        ])
        .arg(examples.join("Cargo.toml")))?;
    for m in ["web", "wc"] {
        fs::copy(
            examples.join(format!("target/wasm32-wasip1/release/{m}.wasm")),
            dir.join(format!("{m}.wasm")),
        )
        .map_err(|e| format!("{m}.wasm: {e}"))?;
    }
    let prefix = |formula: &str| -> Result<String> {
        let out = Command::new("brew")
            .args(["--prefix", formula])
            .output()
            .map_err(|e| format!("brew: {e}"))?;
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let hint =
        "C and Go modules need: brew bundle (llvm, lld, wasi-libc, wasi-runtimes, go, tinygo)";
    sh(Command::new(format!("{}/bin/clang", prefix("llvm")?))
        .args(["--target=wasm32-wasip1", "-O2"])
        .arg(format!(
            "--sysroot={}/share/wasi-sysroot",
            prefix("wasi-libc")?
        ))
        .arg("-o")
        .arg(dir.join("hello-c.wasm"))
        .arg(examples.join("c/hello.c")))
    .map_err(|e| format!("{e} ({hint})"))?;
    sh(Command::new("tinygo")
        .args(["build", "-target=wasip1", "-o"])
        .arg(dir.join("hello-go.wasm"))
        .arg(examples.join("go/hello.go")))
    .map_err(|e| format!("{e} ({hint})"))?;
    // ADR-42: each also compiled and signed for /bin/aot; the demo runs twice.
    let key = aotc::dev_key()?;
    for m in ["web", "wc", "hello-c", "hello-go"] {
        let wasm = fs::read(dir.join(format!("{m}.wasm"))).map_err(|e| e.to_string())?;
        fs::write(dir.join(format!("{m}.aot")), aotc::make(&wasm, &key)?)
            .map_err(|e| e.to_string())?;
    }
    HEADLESS.store(true, Ordering::Relaxed);
    // the demo runs on both engines (about 3 minutes).
    SESSION_SECS.store(400, Ordering::Relaxed);
    let out = build(Platform::Qemu, true, true).and_then(|loader| {
        disk_image(&qemu_disk(), None)?;
        boot(
            "demo-edge",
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
                Step::Do(&edge_upload),
                // The web server, from the console: it outlives the SSH sessions below.
                Step::Send("run --net 'listen tcp 80' /root/web.wasm &\r"),
                Step::Expect("web: serving on port 80"),
                Step::Do(&edge_run),
                // again, every module compiled ahead of time (/bin/aot).
                Step::Send("kill run\r"),
                Step::Expect("> "),
                Step::Send("run --engine aot --net 'listen tcp 80' /root/web.wasm &\r"),
                Step::Expect("web: serving on port 80"),
                Step::Do(&edge_run_aot),
                // ADR-43: a WASI 0.2 HTTP component on port 80, reached from the Mac
                // (the host's 8080) as a browser would.
                Step::Send("kill aot\r"),
                Step::Expect("> "),
                Step::Send(
                    "run --net 'listen tcp 80' /usr/share/wasm/examples/hello_http.wasm &\r",
                ),
                Step::Expect("serving wasi:http on port 80"),
                Step::Do(&edge_http),
                Step::Send("shutdown\r"),
                Step::Expect("Powering off."),
                Step::Off,
            ],
        )
    });
    HEADLESS.store(false, Ordering::Relaxed);
    let out = out?;
    let m = metrics(&out);
    let get = |k: &str| m.iter().find(|(n, _)| n == k).map(|&(_, v)| v);
    if let Some(prompt) = get("prompt_us") {
        let ms = prompt.saturating_sub(get("selftest_us").unwrap_or(0)) as f64 / 1000.0;
        println!("demo-edge: boot to the login prompt in {ms:.1} ms of the VM's time");
    }
    println!("DEMO-EDGE: PASS");
    Ok(())
}

/// `demo-edge`: the modules go up over SSH.
fn edge_upload() -> Result {
    let dir = root().join("target/demo-edge");
    let files: Vec<String> = ["web", "wc", "hello-c", "hello-go"]
        .iter()
        .flat_map(|m| ["wasm", "aot"].map(|x| dir.join(format!("{m}.{x}")).display().to_string()))
        .collect();
    let mut args: Vec<&str> = vec!["-q"];
    args.extend(files.iter().map(String::as_str));
    args.push("root@127.0.0.1:/root/");
    let (code, out) = ssh_tool("scp", &args, &[], None)?;
    if code != 0 {
        return Err(format!("scp of the modules: {code} {out:?}"));
    }
    println!(
        "demo-edge: scp put 4 modules on seOS, each also compiled and signed (Rust: web, wc; C: hello-c; Go: hello-go)"
    );
    Ok(())
}

/// `edge_run` with every module on `/bin/aot`.
fn edge_run_aot() -> Result {
    AOT.store(true, Ordering::Relaxed);
    let r = edge_run();
    AOT.store(false, Ordering::Relaxed);
    r
}

/// the HTTP component answers the Mac, as a browser would ask it.
fn edge_http() -> Result {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect("127.0.0.1:8080")
        .map_err(|e| format!("port 8080 (hello_http): {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(20)))
        .map_err(|e| e.to_string())?;
    write!(s, "GET / HTTP/1.1\r\nHost: localhost:8080\r\n\r\n").map_err(|e| e.to_string())?;
    let mut answer = String::new();
    s.read_to_string(&mut answer)
        .map_err(|e| format!("hello_http: {e}"))?;
    if !answer.starts_with("HTTP/1.1 200")
        || !answer.contains("Hello from a WASI 0.2 component on seOS")
    {
        return Err(format!("hello_http answered {answer:?}"));
    }
    println!("demo-edge: a WASI 0.2 HTTP component answered the Mac on port 8080");
    Ok(())
}

/// `demo-edge`: the modules run beside the web server; `crash.wasm` fails and ends alone.
fn edge_run() -> Result {
    let page = |what: &str| -> Result {
        use std::io::{Read, Write};
        let mut s = std::net::TcpStream::connect("127.0.0.1:8080")
            .map_err(|e| format!("port 8080 ({what}): {e}"))?;
        s.set_read_timeout(Some(Duration::from_secs(20)))
            .map_err(|e| e.to_string())?;
        write!(s, "GET / HTTP/1.0\r\n\r\n").map_err(|e| e.to_string())?;
        let mut body = String::new();
        s.read_to_string(&mut body)
            .map_err(|e| format!("web.wasm ({what}): {e}"))?;
        if !body.contains("Hello from WebAssembly on seOS") {
            return Err(format!("web.wasm ({what}) answered {body:?}"));
        }
        Ok(())
    };
    page("before")?;
    let crash = "/usr/share/wasm/crash.wasm";
    let run = run_cmd();
    let line = format!(
        "{run} /root/hello-c.wasm edge; {run} /root/hello-go.wasm edge; echo one two three | {run} /root/wc.wasm; \
         {run} {crash} oob; echo oob=$?; {run} --fuel 200 {crash} loop; echo loop=$?; ping -c 3 10.0.2.2"
    );
    let (code, out) = ssh_run(&["root@127.0.0.1", &line], &[], None)?;
    for want in [
        "hello from C on seOS",
        "hello from Go on seOS",
        "      1       3      14",
        "oob=134",
        "loop=152",
    ] {
        if !out.contains(want) {
            return Err(format!("demo-edge: no {want:?} in {out:?} (exit {code})"));
        }
    }
    let worst = out
        .lines()
        .filter_map(|l| {
            l.split("time=")
                .nth(1)?
                .strip_suffix(" ms")?
                .parse::<f64>()
                .ok()
        })
        .fold(0.0, f64::max);
    page("after the crashes")?;
    println!(
        "demo-edge ({}): hello-c, hello-go and wc ran beside web.wasm, which served the Mac",
        engine_label()
    );
    println!(
        "demo-edge: crash.wasm trapped (134) and looped (stopped, 152); web.wasm still serves; ping to the gateway at most {worst:.3} ms"
    );
    Ok(())
}

/// every dependency's license, from `cargo metadata`, must allow seOS's
/// license (MIT): permissive licenses, or MPL-2.0 (file-level).
/// Vendored outside Cargo: directory, its license, and words its `LICENSE` holds.
const VENDORED: &[(&str, &str, &str)] = &[("tests/wasi-testsuite", "Apache-2.0", "Apache License")];

fn licenses() -> Result {
    let out = cargo()
        .args(["metadata", "--format-version", "1"])
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    let json = String::from_utf8_lossy(&out.stdout);
    let (mut ok, mut bad) = (0, Vec::new());
    // Packages (not their dependency lists) start `{"name":..,"version":..,"id":..,"license":`.
    for chunk in json.split("{\"name\":\"").skip(1) {
        let field = |key: &str| -> Option<&str> {
            let at = chunk.find(&format!("\"{key}\":"))? + key.len() + 3;
            let rest = &chunk[at..];
            rest.strip_prefix('"')
                .map(|r| &r[..r.find('"').unwrap_or(0)])
        };
        let Some(id) = field("id") else { continue };
        if !chunk.contains("\"license\":")
            || id.starts_with("path+file") && !id.contains("/vendor/")
        {
            continue; // seOS's own crates
        }
        let name = &chunk[..chunk.find('"').unwrap_or(0)];
        match field("license") {
            Some(l) if license_allowed(l) => ok += 1,
            l => bad.push(format!("{name} ({})", l.unwrap_or("no license field"))),
        }
    }
    // what is vendored outside Cargo (test material, not in release disks).
    for &(dir, license, text) in VENDORED {
        let found = fs::read_to_string(root().join(dir).join("LICENSE")).unwrap_or_default();
        if !license_allowed(license) || !found.contains(text) {
            bad.push(format!("{dir} ({license}: no LICENSE saying so)"));
        } else {
            ok += 1;
        }
    }
    if !bad.is_empty() {
        return Err(format!(
            "licenses: not allowed with MIT: {}",
            bad.join(", ")
        ));
    }
    println!(
        "licenses: PASS ({ok} dependencies and vendored test suites, all permissive or MPL-2.0)"
    );
    Ok(())
}

/// Whether an SPDX expression (`A OR B`, `A AND B`, `A WITH exception`, parentheses, the old
/// `A/B`) leaves seOS free to license its own code as it chooses.
fn license_allowed(expr: &str) -> bool {
    const ALLOWED: &[&str] = &[
        "MIT",
        "Apache-2.0",
        "BSD-1-Clause",
        "BSD-2-Clause",
        "BSD-3-Clause",
        "0BSD",
        "ISC",
        "Unlicense",
        "Zlib",
        "MPL-2.0",
        "Unicode-3.0",
        "Unicode-DFS-2016",
        "CDLA-Permissive-2.0",
        "OFL-1.1",
        "BSL-1.0",
    ];
    let spaced = expr
        .replace('(', " ( ")
        .replace(')', " ) ")
        .replace('/', " OR ");
    let tokens: Vec<&str> = spaced.split_whitespace().collect();
    // or := and (OR and)*; and := atom (AND atom)*; atom := ( or ) | id [WITH id]
    fn or(t: &[&str], i: &mut usize, ok: &dyn Fn(&str) -> bool) -> bool {
        let mut v = and(t, i, ok);
        while t.get(*i) == Some(&"OR") {
            *i += 1;
            v |= and(t, i, ok);
        }
        v
    }
    fn and(t: &[&str], i: &mut usize, ok: &dyn Fn(&str) -> bool) -> bool {
        let mut v = atom(t, i, ok);
        while t.get(*i) == Some(&"AND") {
            *i += 1;
            v &= atom(t, i, ok);
        }
        v
    }
    fn atom(t: &[&str], i: &mut usize, ok: &dyn Fn(&str) -> bool) -> bool {
        match t.get(*i) {
            Some(&"(") => {
                *i += 1;
                let v = or(t, i, ok);
                *i += 1; // ")"
                v
            }
            Some(id) => {
                *i += 1;
                if t.get(*i) == Some(&"WITH") {
                    *i += 2; // an exception only adds permissions
                }
                ok(id)
            }
            None => false,
        }
    }
    let mut i = 0;
    let v = or(&tokens, &mut i, &|id| ALLOWED.contains(&id));
    v && i == tokens.len()
}

#[test]
fn license_expressions() {
    assert!(license_allowed("MIT OR Apache-2.0"));
    assert!(license_allowed("MIT/Apache-2.0"));
    assert!(license_allowed("(MIT OR Apache-2.0) AND Unicode-3.0"));
    assert!(license_allowed(
        "Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT"
    ));
    assert!(license_allowed("MIT OR Apache-2.0 OR LGPL-2.1-or-later"));
    assert!(!license_allowed("GPL-2.0-only"));
    assert!(!license_allowed("MIT AND SSPL-1.0"));
    assert!(!license_allowed(""));
}

fn check() -> Result {
    build_libsel4()?; // libsel4 headers are needed to type-check the OS crates
    sh(cargo().args(["fmt", "--all", "--check"]))?;
    sh(cargo().args(["clippy", "--", "-D", "warnings"]))?; // host crates (default-members)
    build_apps()?;
    sh(cargo_app("clippy").args(["--", "-D", "warnings"]))?;
    sh(cargo_sel4("clippy").args(["--", "-D", "warnings"]))?;
    sh(cargo().arg("test"))?;
    // ADR-39: Kani proves init's admission of program memory (`resource::admit`);
    // ADR-51: and dmaguard's checks (`dmacheck`).
    if Command::new("cargo-kani").arg("--version").output().is_ok() {
        sh(cargo().args(["kani", "-p", "resource"]))?;
        sh(cargo().args(["kani", "-p", "dmacheck"]))
    } else {
        println!(
            "WARNING: Kani is not installed: `resource::admit` and `dmacheck` NOT proven (cargo install --locked kani-verifier && cargo kani setup)"
        );
        Ok(())
    }
}

/// the headless build, idle with `sshd` running and root's shell logged in: RAM
/// used (`free`), and when `sshd` listened (its log: counter time since the machine started,
/// less init's self-tests, which a normal build does not run).
fn headless_metrics() -> Result<(u64, u64)> {
    HEADLESS.store(true, Ordering::Relaxed);
    let out = build(Platform::Qemu, true, true).and_then(|loader| {
        disk_image(&qemu_disk(), None)?;
        boot(
            "budget-headless",
            &loader,
            &[
                Step::Expect("INIT READY"),
                Step::Expect("login: "),
                Step::Send("root\r"),
                Step::Expect("Password: "),
                Step::Send("root\r"),
                Step::Expect("New password: "),
                Step::Send("root-pw\r"),
                Step::Expect(": "),
                Step::Send("root-pw\r"),
                Step::Expect("/root> "),
                Step::Send("sleep 2; free; cat /var/log/sshd.log\r"),
                Step::Expect(" ms after start)"),
                Step::Expect("> "),
            ],
        )
    });
    HEADLESS.store(false, Ordering::Relaxed);
    let out = out?;
    let used_kib: u64 = out
        .split("total         used")
        .nth(1)
        .and_then(|r| r.lines().nth(1))
        .and_then(|l| l.split_whitespace().nth(2))
        .and_then(|n| n.parse().ok())
        .ok_or("headless: no `free` output")?;
    let ready_ms: u64 = out
        .split(" ms after start)")
        .next()
        .and_then(|r| r.rsplit('(').next())
        .and_then(|n| n.trim().parse().ok())
        .ok_or("headless: no sshd listening line")?;
    let tests = metrics(&out)
        .into_iter()
        .find(|(k, _)| k == "selftest_us")
        .map_or(0, |(_, v)| v);
    Ok((used_kib << 10, (ready_ms * 1000).saturating_sub(tests)))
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
    // The root task embeds the servers (and, in this self-test build, `demo`).
    let embedded: u64 = [
        "ui", "fs", "devices", "nic", "blk", "usb", "dmaguard", "sysinit", "demo",
    ]
    .iter()
    .map(|a| size(&app_elf(a)))
    .sum::<Result<u64>>()?;
    let mut values = vec![
        (
            "init_bytes",
            size(&root().join("target/qemu/rootserver.elf"))?.saturating_sub(embedded),
        ),
        ("ui_bytes", size(&app_elf("ui"))?),
        ("fs_bytes", size(&app_elf("fs"))?),
        ("devices_bytes", size(&app_elf("devices"))?),
        ("usb_bytes", size(&app_elf("usb"))?),
        ("dmaguard_bytes", size(&app_elf("dmaguard"))?),
        // The elfloader image carries kernel, DTB and init.
        ("image_bytes", size(&loader)?),
        (
            "ram_used_bytes",
            ((QEMU_MEM_MIB as u64) << 20).saturating_sub(free),
        ),
        ("init_ram_bytes", metric("init_ram_bytes")?),
        ("shell_bytes", size(&app_elf("shell"))?),
        ("core_bytes", size(&app_elf("coreutils"))?),
        ("fetch_bytes", size(&app_elf("fetch"))?),
        ("httpd_bytes", size(&app_elf("httpd"))?),
        ("sshd_bytes", size(&app_elf("sshd"))?),
        ("aot_bytes", size(&app_elf("aot"))?),
        (
            "bin_bytes",
            dir_size(&root().join("target/qemu/rootfs/bin"))?,
        ),
        // M1: the system on the disk (everything in the system partition's tree), but what
        // only tests use (not on release disks; nor the modules compiled
        // and signed with the development key).
        (
            "system_disk_bytes",
            tree_size(&root().join("target/qemu/rootfs"))?
                .saturating_sub(
                    tree_size(
                        &root()
                            .join("target/qemu/rootfs")
                            .join(wasi::GUEST_DIR.trim_start_matches('/')),
                    )
                    .unwrap_or(0),
                )
                .saturating_sub(aot_files_size(
                    &root().join("target/qemu/rootfs/usr/share/wasm"),
                )),
        ),
        ("rust_loc", rust_loc(&root())?),
        ("root_task_loc", root_task_loc(&root())),
        ("tcb_loc", tcb_loc(&root())),
        ("deps", deps(&root())?),
    ];
    let (ram, ready) = headless_metrics()?;
    values.push(("ram_headless_bytes", ram));
    values.push(("sshd_ready_us", ready));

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
        let over_limit = limit > 0 && value > limit;
        let flag = if over_limit {
            "  OVER BUDGET"
        } else if change.is_some_and(|c| c > 5.0) {
            "  >5%: explain in report"
        } else {
            ""
        };
        let limit = if limit > 0 {
            limit.to_string()
        } else {
            "-".into()
        };
        println!("{name:<16} {value:>12} {limit:>12} {shown:>9}{flag}");
        if over_limit {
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
/// The `.aot` files under `dir` (test disks only, ADR-42).
fn aot_files_size(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => aot_files_size(&e.path()),
            Ok(t) if t.is_file() && e.path().extension().is_some_and(|x| x == "aot") => {
                e.metadata().map_or(0, |m| m.len())
            }
            _ => 0,
        })
        .sum()
}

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
/// Lines of code in `text`: not blank, not comments; with `skip_selftest`, without the items
/// under `#[cfg(feature = "selftest")]` (test builds only).
fn code_lines(text: &str, skip_selftest: bool) -> u64 {
    let mut n = 0;
    let mut lines = text.lines().map(str::trim);
    while let Some(l) = lines.next() {
        if skip_selftest && l.starts_with("#[cfg(feature = \"selftest\")]") {
            // The item after it: to its closing brace (or its `;`).
            let mut depth = 0i64;
            for l in lines.by_ref() {
                depth += l.matches('{').count() as i64 - l.matches('}').count() as i64;
                if depth <= 0 && (l.ends_with('}') || l.ends_with(';') || l.ends_with("},")) {
                    break;
                }
            }
            continue;
        }
        if !l.is_empty() && !l.starts_with("//") {
            n += 1;
        }
    }
    n
}

/// the root task's code in a normal build (`init` without its self-tests).
fn root_task_loc(root: &Path) -> u64 {
    fs::read_dir(root.join("servers/init/src"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension().is_some_and(|e| e == "rs")
                && !p
                    .file_name()
                    .is_some_and(|n| n == "selftest.rs" || n == "proctest.rs")
        })
        .map(|p| code_lines(&fs::read_to_string(&p).unwrap_or_default(), true))
        .sum()
}

/// the trusted computing base's code: the kernel as built (the pruned C file the
/// build compiles), the root task, and the device drivers (`drivers/`).
fn tcb_loc(root: &Path) -> u64 {
    let kernel = fs::read_to_string(root.join("target/qemu/boot/kernel/kernel_all_pp_prune.c"))
        .map_or(0, |t| code_lines(&t, false));
    let mut drivers = 0;
    for entry in fs::read_dir(root.join("drivers"))
        .into_iter()
        .flatten()
        .flatten()
    {
        for f in fs::read_dir(entry.path().join("src"))
            .into_iter()
            .flatten()
            .flatten()
        {
            if f.path().extension().is_some_and(|e| e == "rs") {
                drivers += code_lines(&fs::read_to_string(f.path()).unwrap_or_default(), false);
            }
        }
    }
    let root_task = root_task_loc(root);
    println!("tcb: kernel {kernel}, root task {root_task}, drivers {drivers} lines");
    kernel + root_task + drivers
}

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

/// timing limits of the test steps (a key's echo, ping) are times this under TCG
/// (`--assured`, `--tcg`): the CPU is emulated, several times slower; what they check still runs.
fn tcg_factor() -> u64 {
    if accel().is_none() { 10 } else { 1 }
}

fn bench(runs: usize, save: bool) -> Result {
    if accel().is_none() {
        println!(
            "WARNING: no HVF/KVM (QEMU TCG emulation): timings are NOT valid and are not compared to budgets."
        );
    }
    let loader = build(Platform::Qemu, true, true)?;
    tls_server()?;
    // a busy host voids the timings (the earlier ran at load 4-5.5); said, not refused.
    let load = Command::new("sysctl").args(["-n", "vm.loadavg"]).output();
    if let Some(one) = load.ok().and_then(|o| {
        String::from_utf8_lossy(&o.stdout)
            .split_whitespace()
            .nth(1)
            .and_then(|l| l.parse::<f64>().ok())
    }) && one > 2.0
    {
        println!(
            "WARNING: the host's load is {one:.1} (1 min): timings may be slow; run bench on a quiet Mac."
        );
    }
    // the CPU benchmarks on wasmi add about a minute to each boot.
    SESSION_SECS.store(300, Ordering::Relaxed);
    let mut samples: Vec<(String, Vec<u64>)> = Vec::new();
    for i in 1..=runs {
        disk_image(&qemu_disk(), None)?;
        let out = boot(
            &format!("bench-{i:02}"),
            &loader,
            &[
                vec![Step::Expect("METRIC prompt_us="),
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
                Step::Send("membench\r"),
                Step::Expect("membench: "),
                Step::Expect("> "),
                Step::Send("ipcload\r"),
                Step::Expect("ipcload: "),
                Step::Expect("> "),
                Step::Send("netbench\r"),
                Step::Expect("netbench: "),
                Step::Expect("> "),
                Step::Send("nettest\r"),
                Step::Expect("nettest: "),
                Step::Expect("> "),
                Step::Send("fetch -o /tmp/ca.pem http://10.0.2.2:18081/ca.pem\r"),
                Step::Expect("> "),
                // three handshakes, the fastest kept (`fetch_metrics`): one varied
                // from 1.8 to 23 ms with the same code, as the Mac's TLS server was busy.
                Step::Send("fetch -v --cacert /tmp/ca.pem -o /tmp/t https://10.0.2.2:18443/bytes/10; fetch -v --cacert /tmp/ca.pem -o /tmp/t https://10.0.2.2:18443/bytes/10\r"),
                Step::Expect("> "),
                Step::Send("fetch -v --cacert /tmp/ca.pem -o /root/b https://10.0.2.2:18443/bytes/20000000\r"),
                Step::Expect("fetch: body in "),
                Step::Expect("> "),
                Step::Send("time run /usr/share/wasm/hello.wasm\r"),
                Step::Expect("real "),
                Step::Expect("> "),
                // ADR-44: TCP with a packet-filter plugin (`count`), on each engine. After
                // `time run`: the plugin's host loads /bin/wasm, which a cold start
                // must not find in the cache.
                Step::Send("cp /usr/share/wasm/netfilter/count.wasm /tmp/nf-count.wasm; netbench --plugin wasmi /tmp/nf-count.wasm\r"),
                Step::Expect("netbench: plugin wasmi"),
                Step::Expect("> "),
                Step::Send("netbench --plugin aot /usr/share/wasm/netfilter/count.wasm\r"),
                Step::Expect("netbench: plugin aot"),
                Step::Expect("> "),
                // the CPU benchmarks, native then as a module (same source).
                Step::Send("cpubench\r"),
                Step::Expect("CPU native coremark "),
                Step::Expect("> "),
                Step::Send("run --memory 32 /usr/share/wasm/cpu.wasm\r"),
                Step::Expect("CPU wasmi coremark "),
                Step::Expect("> "),
                // ADR-42: the same module compiled ahead of time, on /bin/aot.
                Step::Send("run --engine aot --env CPU_ENGINE=aot --memory 32 /usr/share/wasm/cpu.wasm\r"),
                Step::Expect("CPU aot coremark "),
                Step::Expect("> "),
                // the WebAssembly web server, 8 MB over the loopback (into /root/b: /tmp
                // holds 2 MiB).
                Step::Send("run /usr/share/wasm/examples/web.wasm &\r"),
                Step::Expect("web: serving on port 80"),
                Step::Send("fetch -v -o /root/b http://localhost/bytes/8000000; kill run\r"),
                Step::Expect("fetch: body in "),
                Step::Expect("> ")],
            ]
            .into_iter()
            .chain(
                // the headless build (the merge gates' since the desktop froze) has no
                // USB input or screen to time.
                [
                    vec![input(
                    r#"[{"type":"abs","data":{"axis":"x","value":9000}},{"type":"abs","data":{"axis":"y","value":9000}}]"#,
                ),
                Step::Expect("METRIC usb_pointer_to_screen_us="),
                Step::Expect("\n")],
                // Keys go to the window with the focus: a Terminal shows them.
                open_app(Target::Qemu, 0),
                    vec![monitor("sendkey x"),
                    Step::Expect("METRIC usb_key_to_screen_us="),
                    Step::Expect("\n")],
                ]
                .into_iter()
                .filter(|_| !headless()),
            )
            .flatten()
            .collect::<Vec<_>>(),
        )?;
        let mut m = metrics(&out);
        m.extend(fetch_metrics(&out));
        m.extend(cpu_metrics(&out)?);
        let get = |k: &str| m.iter().find(|(n, _)| n == k).map(|&(_, v)| v);
        if let (Some(prompt), Some(tests)) = (get("prompt_us"), get("selftest_us")) {
            m.push(("boot_to_prompt_us".into(), prompt.saturating_sub(tests)));
        }
        for (k, v) in m.into_iter().filter(|(k, _)| {
            k.ends_with("_us")
                || k.ends_with("_ns")
                || k.ends_with("_ms")
                || k.ends_with("_mbps")
                || k.ends_with("_pct")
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

/// `fetch -v`'s lines as metrics: `tls_connect_us` (TCP connect and TLS handshake: the fastest
/// of the session's) and `https_mbps` (the last HTTPS body: the large one).
fn fetch_metrics(out: &str) -> Vec<(String, u64)> {
    let number = |l: &str, after: &str| -> Option<u64> {
        let rest = &l[l.find(after)? + after.len()..];
        rest.split(|c: char| !c.is_ascii_digit())
            .next()?
            .parse()
            .ok()
    };
    let mut m = Vec::new();
    let (mut tls, mut https) = (None::<u64>, None);
    // Whose body the next "body in" line is: the HTTPS server's, or web.wasm's.
    let mut body = "https_mbps";
    for l in out.lines() {
        if l.contains("fetch: connected to localhost:80 ") {
            body = "wasm_http_mbps";
        }
        if l.contains("fetch: connected to 10.0.2.2:18443") {
            body = "https_mbps";
            if let Some(v) = number(l, " in ") {
                tls = Some(tls.map_or(v, |t: u64| t.min(v)));
            }
        }
        if l.starts_with("fetch: body in ") {
            match number(l, ", ") {
                Some(v) if body == "https_mbps" => https = Some(v),
                Some(v) => m.push((body.to_string(), v)),
                None => {}
            }
        }
        // `time run hello.wasm`, the only `time` in the session.
        if let Some(ms) = l
            .trim()
            .strip_prefix("real ")
            .and_then(|r| r.strip_suffix(" ms"))
            && let Ok(ms) = ms.parse::<f64>()
        {
            m.push(("wasm_start_us".to_string(), (ms * 1000.0) as u64));
        }
    }
    m.extend(tls.map(|v| ("tls_connect_us".to_string(), v)));
    m.extend(https.map(|v| ("https_mbps".to_string(), v)));
    m
}

/// `CPU <engine> <kernel> us=<µs> sum=<checksum>` lines (crates/cpubench)
/// as `cpu_<kernel>_<engine>_us`, and each engine's time against native code as
/// `<engine>_cpu_ratio_<kernel>_pct` (`wasm_` for wasmi: 1250 = 12.5 times slower). Every engine
/// must give native code's checksum: anything else is a miscompiled kernel.
fn cpu_metrics(out: &str) -> Result<Vec<(String, u64)>> {
    let mut runs: Vec<(String, String, u64, String)> = Vec::new();
    for l in out.lines() {
        let mut w = l.trim().split(' ');
        if w.next() != Some("CPU") {
            continue;
        }
        let (Some(engine), Some(kernel), Some(us), Some(sum)) =
            (w.next(), w.next(), w.next(), w.next())
        else {
            continue;
        };
        let (Some(us), Some(sum)) = (
            us.strip_prefix("us=").and_then(|v| v.parse().ok()),
            sum.strip_prefix("sum="),
        ) else {
            continue;
        };
        runs.push((
            engine.replace('-', "_"),
            kernel.to_string(),
            us,
            sum.to_string(),
        ));
    }
    let mut m = Vec::new();
    for (engine, kernel, us, sum) in &runs {
        m.push((format!("cpu_{kernel}_{engine}_us"), *us));
        if engine == "native" {
            continue;
        }
        let Some((_, _, native, want)) = runs.iter().find(|r| r.0 == "native" && r.1 == *kernel)
        else {
            continue;
        };
        if sum != want {
            return Err(format!(
                "cpu: {kernel} on {engine} gave checksum {sum}, native code {want}"
            ));
        }
        let prefix = if engine == "wasmi" { "wasm" } else { engine };
        m.push((
            format!("{prefix}_cpu_ratio_{kernel}_pct"),
            us * 100 / (*native).max(1),
        ));
    }
    Ok(m)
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
/// A partition of the GPT: type, name, first and last sector.
type Part = ([u8; 16], &'static str, u64, u64);

/// GPT partition types, in GPT byte order (the first three fields little-endian).
const ESP_TYPE: [u8; 16] = [
    0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9, 0x3b,
];
/// ADR-62: the A/B disk's own types; `abi::disk` and `boot/chooser` have the same.
const DATA_TYPE: [u8; 16] = [
    0x7a, 0xda, 0x05, 0x5e, 0x6e, 0x6d, 0x6b, 0x4c, 0x9a, 0x3a, 0x00, 0x00, 0x00, 0x00, 0x0d, 0x01,
];
const SYS_A_TYPE: [u8; 16] = [
    0x00, 0x5a, 0x05, 0x5e, 0x6e, 0x6d, 0x6b, 0x4c, 0x9a, 0x3a, 0x00, 0x00, 0x00, 0x00, 0x0a, 0x01,
];
const SYS_B_TYPE: [u8; 16] = [
    0x00, 0x5b, 0x05, 0x5e, 0x6e, 0x6d, 0x6b, 0x4c, 0x9a, 0x3a, 0x00, 0x00, 0x00, 0x00, 0x0b, 0x01,
];
const STATE_TYPE: [u8; 16] = [
    0xa7, 0x57, 0x05, 0x5e, 0x6e, 0x6d, 0x6b, 0x4c, 0x9a, 0x3a, 0x00, 0x00, 0x00, 0x00, 0x05, 0x01,
];
const BOOT_A_TYPE: [u8; 16] = [
    0x9e, 0x3e, 0x6c, 0x6f, 0x8a, 0x2b, 0x1d, 0x4b, 0x9c, 0x55, 0x5e, 0x05, 0xb0, 0x07, 0x0a, 0x01,
];
const BOOT_B_TYPE: [u8; 16] = [
    0x9e, 0x3e, 0x6c, 0x6f, 0x8a, 0x2b, 0x1d, 0x4b, 0x9c, 0x55, 0x5e, 0x05, 0xb0, 0x07, 0x0b, 0x01,
];

fn gpt(sectors: u64, parts: &[Part]) -> Vec<u8> {
    const DISK_ID: [u8; 16] = *b"sel4-os-disk-id!";
    let mut disk = vec![0u8; (sectors * 512) as usize];

    let mbr = &mut disk[446..512];
    mbr[4] = 0xee; // protective partition covering the whole disk
    mbr[8..12].copy_from_slice(&1u32.to_le_bytes());
    mbr[12..16].copy_from_slice(&((sectors - 1).min(u32::MAX as u64) as u32).to_le_bytes());
    mbr[64..66].copy_from_slice(&[0x55, 0xaa]);

    let mut entries = vec![0u8; 128 * 128];
    for (k, &(kind, name, first, last)) in parts.iter().enumerate() {
        let e = &mut entries[k * 128..(k + 1) * 128];
        e[0..16].copy_from_slice(&kind);
        // A unique partition GUID, fixed so that builds are reproducible.
        let mut id = *b"seos-part-......";
        id[10..10 + name.len().min(6)].copy_from_slice(&name.as_bytes()[..name.len().min(6)]);
        id[15] = b'0' + k as u8;
        e[16..32].copy_from_slice(&id);
        e[32..40].copy_from_slice(&first.to_le_bytes());
        e[40..48].copy_from_slice(&last.to_le_bytes());
        for (i, c) in name.encode_utf16().enumerate() {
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

/// ADR-62: the A/B disk, as (first, last) sectors, 1 MiB aligned.
struct Layout {
    esp: (u64, u64),
    state: (u64, u64),
    boot_a: (u64, u64),
    boot_b: (u64, u64),
    data: (u64, u64),
    sys_a: (u64, u64),
    sys_b: (u64, u64),
}

const STATE_SECTORS: u64 = 1 << 11;
const BOOT_SECTORS: u64 = 8 << 11;

/// A system slot: `/bin`, `/sbin` and `/usr` (about 20 MB; the test suites are on the data
/// partition, in `/usr/local`).
fn sys_slot_sectors() -> u64 {
    48 << 11
}

/// ESP, slots' state, boot slots A and B, the data partition, system slots A and B (at the
/// end, before the backup GPT).
fn layout() -> Result<Layout> {
    let sectors = disk_sectors();
    let slot = sys_slot_sectors();
    let esp = (ESP_FIRST, ESP_FIRST + ESP_SECTORS - 1);
    let state = (esp.1 + 1, esp.1 + STATE_SECTORS);
    let boot_a = (state.1 + 1, state.1 + BOOT_SECTORS);
    let boot_b = (boot_a.1 + 1, boot_a.1 + BOOT_SECTORS);
    let end = (sectors - 34) / 2048 * 2048;
    let data_min = boot_b.1 + 1 + (32 << 11);
    if end < data_min + 2 * slot {
        return Err(format!("a {} MiB disk is too small", sectors >> 11));
    }
    Ok(Layout {
        esp,
        state,
        boot_a,
        boot_b,
        data: (boot_b.1 + 1, end - 2 * slot - 1),
        sys_a: (end - 2 * slot, end - slot - 1),
        sys_b: (end - slot, end - 1),
    })
}

/// A disk image (ADR-21): GPT with an EFI system partition (FAT32, holding
/// \EFI\BOOT\BOOTAA64.EFI when `efi` is given) and the system partition (ext2 made by mke2fs
/// from a small tree: /etc/fs, /home, /tmp).
/// `efi`: the EFI image and the machine it is for (`vbox`, `qemu-efi`); none for QEMU's
/// `-kernel` disks.
fn disk_image(path: &Path, efi: Option<(&Path, Platform)>) -> Result {
    // the kind of machine, in the slot's os-release (`update` compares bundles').
    let variant = efi.map_or(Platform::Qemu.name(), |(_, p)| p.name());
    let efi = efi.map(|(e, _)| e);
    for (t, hint) in [
        ("mformat", "brew install mtools"),
        ("mke2fs", "brew install e2fsprogs"),
    ] {
        if !has_tool(t) {
            return Err(format!("{t} is required ({hint})"));
        }
    }
    let sectors = disk_sectors();
    let l = layout()?;
    let dir = path.parent().unwrap().to_path_buf();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    // The system partition: mke2fs into its own file, then copied into place.
    let tree = dir.join("rootfs");
    let _ = fs::remove_dir_all(&tree);
    for d in ["bin", "etc", "home", "tmp"] {
        fs::create_dir_all(tree.join(d)).map_err(|e| e.to_string())?;
    }
    let write = |p: &str, data: &[u8]| fs::write(tree.join(p), data).map_err(|e| e.to_string());
    // ADR-62: in the system slot, which an update replaces (`/etc` stays).
    fs::create_dir_all(tree.join("usr/lib")).map_err(|e| e.to_string())?;
    write(
        "usr/lib/os-release",
        format!(
            "NAME=seOS\nID=seos\nVERSION_ID={VERSION}\nVARIANT_ID={variant}\nPRETTY_NAME=\"seOS {VERSION}\"\n"
        )
        .as_bytes(),
    )?;
    write(
        "etc/fs",
        b"# Block cache size of fs, in KiB (at most 2024).\ncache_kib=2048\n",
    )?;
    write(
        "etc/ui",
        b"# Screen size in pixels (at least 640 x 480), applied at the next login screen.\n# Above 1920 x 1080, raise ui's memory in /etc/services: the framebuffer takes\n# width x height x 4 bytes, rounded up to a power of two (8 MiB here).\nwidth = 1920\nheight = 1080\n",
    )?;
    write(
        "etc/apps",
        "# The desktop's application menu, one per line: name | command | icon.\n\
         Terminal | terminal | ▣\n\
         Text Editor | editor | ▤\n\
         File Manager | files | ▦\n\
         System Info | sysinfo | ◉\n\
         Paint | paint-demo | ◆\n"
            .as_bytes(),
    )?;
    // new inbound connections blocked, except the web servers', mDNS and
    // ping. `fw allow …` adds rules; `fw reload` after editing.
    write(
        "etc/firewall",
        b"# The packet filter. First matching rule wins; see `fw` and the user guide.\n\
          in = deny\n\
          out = allow\n\
          log = on\n\
          allow = in tcp port 22      # sshd\n\
          allow = in tcp port 80      # httpd\n\
          allow = in tcp port 8443    # httpd --tls\n\
          allow = in udp port 5353    # mDNS (<hostname>.local)\n\
          allow = in icmp             # ping\n",
    )?;
    // the daemons svcmgr runs at boot.
    write(
        "etc/services",
        b"# Changes to the system services (restart, memory; see services.md) and the daemons\n\
          # that svcmgr starts at boot and again when they end.\n\
          \n\
          [daemon httpd]\n\
          binary = /bin/httpd\n\
          args = --tls 8443\n\
          user = root\n\
          restart = always\n\
          \n\
          [daemon sshd]\n\
          binary = /bin/sshd\n\
          user = root\n\
          restart = always\n",
    )?;
    write(
        "etc/shrc",
        b"# Run by the shell when it starts, one command per line.\nexport EDITOR=edit\n",
    )?;
    install_programs(&tree)?;
    // what only tests use (the WASI test suite, applications), not in release disks.
    // ADR-63: test bundles for `update verify`: whole, altered, untrusted.
    if !reproducible() {
        let tests = tree.join("usr/local/share/update-tests");
        fs::create_dir_all(&tests).map_err(|e| e.to_string())?;
        let boot = b"seOS update test: a boot image\n".repeat(160);
        let (records, _) = sys_records(
            &[
                vec![0u8; 4096],
                vec![1u8; 4096],
                vec![0u8; 8192],
                vec![3u8; 4096],
            ]
            .concat(),
        );
        let key = aotc::update_key()?;
        let good = bundle_bytes("999.0.1-test", variant, &boot, &records, 8, &key);
        let old = bundle_bytes("0.0.1", variant, &boot, &records, 8, &key);
        let other = if variant == "vbox" {
            "qemu-efi"
        } else {
            "vbox"
        };
        let foreign = bundle_bytes("999.0.1-test", other, &boot, &records, 8, &key);
        let mut bad = good.clone();
        bad[update::HEADER + 10] ^= 1;
        let untrusted = bundle_bytes("999.0.1-test", variant, &boot, &records, 8, &[9u8; 32]);
        for (name, b) in [
            ("good", &good),
            ("bad", &bad),
            ("untrusted", &untrusted),
            ("old", &old),
            ("foreign", &foreign),
        ] {
            fs::write(tests.join(format!("{name}.upd")), b).map_err(|e| e.to_string())?;
        }
    }
    if !reproducible() {
        wasi::install(&tree)?;
    }
    // the WebAssembly specification tests (`cargo xtask spec` only).
    if spec::wanted() {
        spec::install(&tree)?;
    }
    // real WebAssembly software (`cargo xtask workloads` only).
    if workloads::wanted() {
        workloads::install(&tree)?;
    }
    install_accounts(&tree)?;
    if reproducible() {
        set_times(&tree)?;
    }
    // ADR-62: `/bin`, `/sbin` and `/usr` go to system slot A (ext2, read-only at
    // run time); the rest, with those three empty, to the data partition (ext3). They are moved
    // out of the tree for `mke2fs`, then back (`budget` measures the whole tree).
    let systree = dir.join("systree");
    let _ = fs::remove_dir_all(&systree);
    fs::create_dir_all(&systree).map_err(|e| e.to_string())?;
    // `/usr/local`: the machine's own programs (`/usr/local/bin`) and, on test disks, the test
    // suites, on the data partition; the slot has it empty (which `ls /usr` shows).
    let local = dir.join("local");
    let _ = fs::remove_dir_all(&local);
    fs::create_dir_all(tree.join("usr/local/bin")).map_err(|e| e.to_string())?;
    let mv = |a: &Path, b: &Path| fs::rename(a, b).map_err(|e| format!("{}: {e}", a.display()));
    mv(&tree.join("usr/local"), &local)?;
    for d in ["bin", "sbin", "usr"] {
        mv(&tree.join(d), &systree.join(d))?;
        fs::create_dir(tree.join(d)).map_err(|e| e.to_string())?;
    }
    fs::create_dir(systree.join("usr/local")).map_err(|e| e.to_string())?;
    mv(&local, &tree.join("usr/local"))?;
    let sys = dir.join("sys.img");
    let _ = fs::remove_file(&sys);
    let made = sh(tool("mke2fs")
        .args([
            "-q",
            "-t",
            "ext2",
            "-b",
            "4096",
            "-O",
            "^dir_index",
            "-L",
            "seos-sys",
            "-F",
        ])
        .args(if reproducible() {
            vec![
                "-U",
                "5e05e050-0000-4000-8000-000000000003",
                "-E",
                "hash_seed=5e05e050-0000-4000-8000-000000000004",
            ]
        } else {
            vec![]
        })
        .arg("-d")
        .arg(&systree)
        .arg(&sys)
        .arg(format!("{}k", (l.sys_a.1 + 1 - l.sys_a.0) / 2)))
    .and_then(|()| set_owners(&systree, &sys));
    made?;
    // ADR-64: on test disks that boot through the chooser, this very system as a
    // bundle (`update_tests`: A to B and back).
    if let Some(efi) = efi.filter(|_| !reproducible()) {
        let boot = fs::read(efi).map_err(|e| e.to_string())?;
        let (records, blocks) = sys_records(&fs::read(&sys).map_err(|e| e.to_string())?);
        let bundle = bundle_bytes(
            UPDATE_TEST_VERSION,
            variant,
            &boot,
            &records,
            blocks,
            &aotc::update_key()?,
        );
        fs::write(tree.join("usr/local/share/update-tests/real.upd"), bundle)
            .map_err(|e| e.to_string())?;
    }
    let part = dir.join("system.img");
    let _ = fs::remove_file(&part);
    let kib = (l.data.1 + 1 - l.data.0) / 2; // 512-byte sectors
    sh(tool("mke2fs")
        .args([
            "-q",
            // ADR-52: ext3, a 4 MiB journal (fs writes metadata through it).
            "-t",
            "ext3",
            "-J",
            "size=4",
            "-b",
            "4096",
            "-O",
            "^dir_index",
            "-L",
            "seOS",
            "-F",
        ])
        .args(if reproducible() {
            vec![
                "-U",
                "5e05e050-0000-4000-8000-000000000001",
                "-E",
                "hash_seed=5e05e050-0000-4000-8000-000000000002",
            ]
        } else {
            vec![]
        })
        .arg("-d")
        .arg(&tree)
        .arg(&part)
        .arg(format!("{kib}k")))?;
    set_owners(&tree, &part)?;
    // The tree whole again (the data partition is made).
    mv(&tree.join("usr/local"), &local)?;
    for d in ["bin", "sbin", "usr"] {
        fs::remove_dir_all(tree.join(d)).map_err(|e| e.to_string())?;
        mv(&systree.join(d), &tree.join(d))?;
    }
    fs::remove_dir(tree.join("usr/local")).map_err(|e| e.to_string())?;
    mv(&local, &tree.join("usr/local"))?;
    let mut disk = gpt(
        sectors,
        &[
            (ESP_TYPE, "EFI", l.esp.0, l.esp.1),
            (STATE_TYPE, "seos-state", l.state.0, l.state.1),
            (BOOT_A_TYPE, "seos-boot-a", l.boot_a.0, l.boot_a.1),
            (BOOT_B_TYPE, "seos-boot-b", l.boot_b.0, l.boot_b.1),
            (DATA_TYPE, "seos-data", l.data.0, l.data.1),
            (SYS_A_TYPE, "seos-sys-a", l.sys_a.0, l.sys_a.1),
            (SYS_B_TYPE, "seos-sys-b", l.sys_b.0, l.sys_b.1),
        ],
    );
    let mut put = |first: u64, bytes: &[u8]| {
        let at = (first * 512) as usize;
        disk[at..at + bytes.len()].copy_from_slice(bytes);
    };
    put(l.data.0, &fs::read(&part).map_err(|e| e.to_string())?);
    put(l.sys_a.0, &fs::read(&sys).map_err(|e| e.to_string())?);
    // The UEFI boot (VirtualBox, `qemu-efi`): the elfloader's image in boot slot A, which the
    // chooser on the ESP starts.
    if let Some(efi) = efi {
        let image = fs::read(efi).map_err(|e| e.to_string())?;
        if image.len() as u64 > BOOT_SECTORS * 512 {
            return Err(format!(
                "{}: {} bytes, over a boot slot",
                efi.display(),
                image.len()
            ));
        }
        put(l.boot_a.0, &image);
    }
    fs::write(path, disk).map_err(|e| e.to_string())?;
    let esp = format!("{}@@{}", path.display(), ESP_FIRST * 512);
    let mtools = |t: &str, args: &[&str]| sh(Command::new(t).arg("-i").arg(&esp).args(args));
    let size = (l.esp.1 - l.esp.0 + 1).to_string();
    let hidden = ESP_FIRST.to_string();
    mtools(
        "mformat",
        &[
            "-F", "-v", "SEL4", "-N", "5E05E050", "-T", &size, "-H", &hidden, "-h", "1", "-s",
            "63", "::",
        ],
    )?;
    if efi.is_some() {
        let chooser = chooser()?;
        mtools("mmd", &["::/EFI", "::/EFI/BOOT"])?;
        mtools(
            "mcopy",
            &[&chooser.display().to_string(), "::/EFI/BOOT/BOOTAA64.EFI"],
        )?;
    }
    Ok(())
}

/// ADR-62: `boot/chooser`, the UEFI application that starts a boot slot (its own
/// workspace and target, `aarch64-unknown-uefi`).
fn chooser() -> Result<PathBuf> {
    let dir = root().join("boot/chooser");
    sh(cargo().current_dir(&dir).args(["build", "-q", "--release"]))?;
    Ok(dir.join("target/aarch64-unknown-uefi/release/chooser.efi"))
}

/// Demo commands installed as `#!/bin/demo` stubs (the others are self-test programs).
const DEMO_COMMANDS: &[&str] = &[
    "hello",
    "exit",
    "counter",
    "spin",
    "crash",
    "greet",
    "typing",
    "parent",
    "wx",
    "hog",
    "input-demo",
];
/// Graphical programs installed as `#!/bin/desk` stubs.
const DESK_COMMANDS: &[&str] = &[
    "session",
    "terminal",
    "files",
    "editor",
    "sysinfo",
    "paint-demo",
    "hello-window",
    "hang",
];
/// Measurement commands installed as `#!/bin/bench` stubs.
const BENCH_COMMANDS: &[&str] = &[
    "fsbench",
    "cpubench",
    "grab",
    "shrink",
    "membench",
    // programs asking `fs` at once.
    "ipcload",
    "ptytest",
    "fscrash",
    "blkcrash",
    // file system churn for the power cut test.
    "fsload",
    "usbtest",
    "mkbig",
    "netbench",
    "netcrash",
    "nettest",
    "pipebench",
    "sectest",
    "stress",
    "fuzz",
    "soak",
    // idle sleeps counting missed timer interrupts (`cargo xtask timers`).
    "timers",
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
    // Headless: no desktop programs (the edge device's disk).
    if !headless() {
        copy("desk", "bin/desk")?;
    }
    copy("bench", "bin/bench")?;
    copy("fetch", "bin/fetch")?;
    copy("httpd", "bin/httpd")?;
    copy("sshd", "bin/sshd")?;
    copy("wasm", "bin/wasm")?;
    // ADR-42: signed modules compiled ahead of time, on Wasmtime.
    copy("aot", "bin/aot")?;
    // test modules for `run` (tests/wasm, Rust for wasm32-wasip1) in /usr/share/wasm.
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
    let modules = tree.join("usr/share/wasm");
    fs::create_dir_all(&modules).map_err(|e| e.to_string())?;
    for m in [
        "hello", "trap", "probe", "files", "escape", "beat", "netprobe", "crash", "tick", "simd",
        "cpu",
    ] {
        let built = root().join(format!("tests/wasm/target/wasm32-wasip1/release/{m}.wasm"));
        fs::copy(&built, modules.join(format!("{m}.wasm")))
            .map_err(|e| format!("{}: {e}", built.display()))?;
    }
    // ADR-43: WASI Preview 2 components (wasm32-wasip2) in /usr/share/wasm/p2.
    const P2: [&str; 6] = ["hello", "files", "escape2", "probe2", "netprobe2", "crash"];
    let mut build = cargo();
    build.args(["build", "-q", "--release", "--target", "wasm32-wasip2"]);
    for m in P2 {
        build.args(["--bin", m]);
    }
    sh(build
        .arg("--manifest-path")
        .arg(root().join("tests/wasm/Cargo.toml")))?;
    fs::create_dir_all(modules.join("p2")).map_err(|e| e.to_string())?;
    for m in P2 {
        let built = root().join(format!("tests/wasm/target/wasm32-wasip2/release/{m}.wasm"));
        fs::copy(&built, modules.join(format!("p2/{m}.wasm")))
            .map_err(|e| format!("{}: {e}", built.display()))?;
    }
    // beat's manifest (a daemon in the tests); escape's box, with a symbolic link
    // out of it to /etc (fs follows none).
    fs::write(
        modules.join("beat.toml"),
        "# What beat.wasm is given.\ndirs = [\"/var/lib/beat:/\"]\nmemory_mib = 2\n",
    )
    .map_err(|e| e.to_string())?;
    // ADR-62: the escape tests make links in it: on the data partition.
    let boxed = tree.join("usr/local/share/wasm/box");
    fs::create_dir_all(&boxed).map_err(|e| e.to_string())?;
    fs::write(boxed.join("inside.txt"), "inside the box\n").map_err(|e| e.to_string())?;
    let _ = fs::remove_file(boxed.join("out"));
    std::os::unix::fs::symlink("/etc", boxed.join("out")).map_err(|e| e.to_string())?;
    // the examples (examples/wasm), with their manifests and pages.
    let examples = root().join("examples/wasm");
    sh(cargo()
        .args([
            "build",
            "-q",
            "--release",
            "--target",
            "wasm32-wasip1",
            "--manifest-path",
        ])
        .arg(examples.join("Cargo.toml")))?;
    let shown = modules.join("examples");
    fs::create_dir_all(shown.join("www")).map_err(|e| e.to_string())?;
    fs::create_dir_all(tree.join("var/lib/counter")).map_err(|e| e.to_string())?;
    for m in ["web", "counter", "wc", "grep"] {
        let built = examples.join(format!("target/wasm32-wasip1/release/{m}.wasm"));
        fs::copy(&built, shown.join(format!("{m}.wasm")))
            .map_err(|e| format!("{}: {e}", built.display()))?;
    }
    // ADR-43: a WASI 0.2 HTTP component (examples/wasm-http).
    let http = root().join("examples/wasm-http");
    sh(cargo()
        .args([
            "build",
            "-q",
            "--release",
            "--target",
            "wasm32-wasip2",
            "--manifest-path",
        ])
        .arg(http.join("Cargo.toml")))?;
    fs::copy(
        http.join("target/wasm32-wasip2/release/hello_http.wasm"),
        shown.join("hello_http.wasm"),
    )
    .map_err(|e| format!("hello_http.wasm: {e}"))?;
    for f in ["web.toml", "counter.toml", "www/index.html"] {
        fs::copy(examples.join(f), shown.join(f)).map_err(|e| format!("{f}: {e}"))?;
    }
    // ADR-44: the packet-filter plugins (examples/wasm-netfilter), and the configs
    // the tests load them with.
    let plugins = root().join("examples/wasm-netfilter");
    sh(cargo()
        .args([
            "build",
            "-q",
            "--release",
            "--target",
            "wasm32-wasip1",
            "--manifest-path",
        ])
        .arg(plugins.join("Cargo.toml")))?;
    let nf = modules.join("netfilter");
    fs::create_dir_all(&nf).map_err(|e| e.to_string())?;
    for m in ["block", "ratelimit", "count", "faulty"] {
        let built = plugins.join(format!("target/wasm32-wasip1/release/{m}.wasm"));
        fs::copy(&built, nf.join(format!("{m}.wasm")))
            .map_err(|e| format!("{}: {e}", built.display()))?;
    }
    for (name, text) in [
        (
            "test-blocked.txt",
            "# The tests' list: QEMU's DNS address.\n10.0.2.3/32\n",
        ),
        ("trap.txt", "trap\n"),
        ("loop.txt", "loop\n"),
        ("rate.txt", "100\n"),
    ] {
        fs::write(nf.join(name), text).map_err(|e| e.to_string())?;
    }
    // ADR-42: test disks carry each module compiled for /bin/aot, signed with the
    // development key `/etc/aot-keys` names (release disks: neither).
    if !reproducible() {
        let key = aotc::dev_key()?;
        aotc::sign_dir(&modules, &key)?;
        aotc::sign_dir(&modules.join("p2"), &key)?;
        aotc::sign_dir(&nf, &key)?;
        aotc::sign_dir(&shown, &key)?;
        fs::write(
            tree.join("etc/aot-keys"),
            format!(
                "# Keys trusted to sign compiled WebAssembly modules (ADR-42), one per line.
{}",
                aotc::key_line(&key, "xtask development key")
            ),
        )
        .map_err(|e| e.to_string())?;
    }
    // The module the fuzzer found: 638,280 imports claimed in 86 bytes.
    fs::copy(
        root().join("tests/wasm/bad/import-count.wasm"),
        modules.join("bad-imports.wasm"),
    )
    .map_err(|e| e.to_string())?;
    copy("sample", "home/sample")?;
    copy("login", "bin/login")?;
    fs::create_dir_all(tree.join("sbin")).map_err(|e| e.to_string())?;
    copy("net", "sbin/net")?;
    copy("svcmgr", "sbin/svcmgr")?;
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
        .chain(
            DESK_COMMANDS
                .iter()
                .filter(|_| !headless())
                .map(|&n| (n, "desk")),
        )
        .chain(["sudo", "passwd", "useradd", "userdel"].map(|n| (n, "login")))
        // ssh-keygen shares sshd's binary (its ed25519).
        .chain([("ssh-keygen", "sshd")])
        // `run app.wasm` is /bin/wasm.
        .chain([("run", "wasm")]);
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
        if reproducible() {
            // Release: the same salts every build. These passwords must be changed at the first
            // login anyway (`change`), and every copy of the OVA has the same ones.
            fixed_bytes(&format!("salt {name}"), &mut salt);
        } else {
            urandom.read_exact(&mut salt).map_err(|e| e.to_string())?;
        }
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
    if reproducible() {
        fixed_bytes("random seed", &mut seed);
    } else {
        urandom.read_exact(&mut seed).map_err(|e| e.to_string())?;
    }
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
            // Not followed: a symbolic link stays one (the earlier box/out -> /etc), and the
            // Mac's own files are never walked.
            let kind = e.file_type().map_err(|e| e.to_string())?;
            let is_dir = kind.is_dir();
            let mode = match rel.as_str() {
                _ if kind.is_symlink() => 0o120777,
                "/etc/users" | "/var/lib/random-seed" | "/home/bob/notes.txt" => 0o100600,
                // The network service's image: init starts it, nobody else needs it.
                "/sbin/net" => 0o100700,
                // The daemons' supervisor: login starts it as root.
                "/sbin/svcmgr" => 0o100700,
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

/// ADR-52: the power cut in the middle of writes, three times on the same disk at
/// different moments of `fsload`'s churn. After each: the host replays the journal and
/// `e2fsck` is clean, and a file `sync`ed before the cut reads back whole. Each next boot
/// mounts what the last cut left (seOS's own replay). `session(name, steps)` boots the disk
/// and cuts the power when the steps end; `check(path)` is `host_check` on that disk.
fn power_cut_during_writes(
    session: &dyn Fn(&str, &[Step]) -> Result,
    check: &dyn Fn(&str) -> Result<String>,
) -> Result {
    for (k, ms) in [700u64, 1900, 3100].into_iter().enumerate() {
        let save: &'static str = Box::leak(
            format!("echo kept-{k} > /root/kept.txt; sync; echo synced-{k}\r").into_boxed_str(),
        );
        let synced: &'static str = Box::leak(format!("synced-{k}").into_boxed_str());
        let wait: &'static dyn Fn() -> Result = Box::leak(Box::new(move || {
            thread::sleep(Duration::from_millis(ms));
            Ok(())
        }));
        session(
            &format!("power-cut-writes-{k}"),
            &[
                Step::Expect("login: "),
                Step::Send("root\r"),
                Step::Expect("Password: "),
                Step::Send("root-pw\r"),
                Step::Expect("/root> "),
                Step::Send(save),
                Step::Expect(synced),
                Step::Expect("> "),
                Step::Send("fsload 60\r"),
                Step::Expect("fsload: running"),
                // The session ends by cutting the VM's power in the middle of the churn.
                Step::Do(wait),
            ],
        )?;
        let kept = check("/root/kept.txt")?;
        if kept != format!("kept-{k}\n") {
            return Err(format!(
                "power cut {k} ({ms} ms into the writes): /root/kept.txt holds {kept:?}"
            ));
        }
        println!("power cut during writes {k} ({ms} ms in): e2fsck clean, the synced file whole");
    }
    println!("power cut during writes test: PASS");
    Ok(())
}

/// Checks the system partition of a raw disk image with the host's e2fsprogs: `e2fsck` replays
/// its journal and finds no error, and `debugfs` reads `path` from it. Returns that file's contents.
fn host_check(disk: &Path, path: &str) -> Result<String> {
    // ADR-62: the data partition; the system slot is checked too, below.
    let l = layout()?;
    let (first, last) = l.data;
    let raw = fs::read(disk).map_err(|e| format!("{}: {e}", disk.display()))?;
    let part = disk.with_extension("check.img");
    fs::write(
        &part,
        &raw[(first * 512) as usize..((last + 1) * 512) as usize],
    )
    .map_err(|e| e.to_string())?;
    // ADR-52: the journal replayed first (nothing else repaired), as the next mount
    // would; then the strict check.
    let replay = tool("e2fsck")
        .args(["-y", "-E", "journal_only"])
        .arg(&part)
        .output()
        .map_err(|e| e.to_string())?;
    if !replay.status.success() {
        return Err(format!(
            "e2fsck could not replay the journal of {}:\n{}",
            disk.display(),
            String::from_utf8_lossy(&replay.stdout)
        ));
    }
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
    // System slot A: read-only at run time, so as it was made.
    let (first, last) = l.sys_a;
    fs::write(
        &part,
        &raw[(first * 512) as usize..((last + 1) * 512) as usize],
    )
    .map_err(|e| e.to_string())?;
    let sys = tool("e2fsck")
        .arg("-fn")
        .arg(&part)
        .output()
        .map_err(|e| e.to_string())?;
    let _ = fs::remove_file(&part);
    if !sys.status.success() {
        return Err(format!(
            "e2fsck found errors on system slot A of {}:\n{}",
            disk.display(),
            String::from_utf8_lossy(&sys.stdout)
        ));
    }
    Ok(String::from_utf8_lossy(&cat.stdout).into_owned())
}

/// VirtualBox boot disk: the disk image with the EFI loader built for VirtualBox's DTS.
/// The boot disk of an EFI platform (`vbox` or `qemu-efi`): GPT, the EFI elfloader in the EFI
/// partition, the system partition.
/// Every file and directory under `dir` gets `RELEASE_EPOCH` as its time (`mke2fs -d` copies
/// the host's).
fn set_times(dir: &Path) -> Result {
    let t = std::time::UNIX_EPOCH + Duration::from_secs(RELEASE_EPOCH);
    for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let (path, kind) = (entry.path(), entry.file_type().map_err(|e| e.to_string())?);
        // A symbolic link is left as it is: following one (the earlier box/out -> /etc) would
        // reach the Mac's own files.
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            set_times(&path)?;
        }
        fs::File::open(&path)
            .and_then(|f| f.set_modified(t))
            .map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(())
}

/// `target/dist/os-VERSION/`: the OVA (OVF + streamOptimized VMDK of a 256 MiB
/// disk with the system installed), release notes, changelog, licences, SHA-256 sums. Made
/// without VirtualBox: `qemu-img` and `tar`. The disk is the same on every build.
/// the user's own VirtualBox VM, `seOS (mine)`, made once from the release OVA. Its
/// disk is in VirtualBox's folder, apart from the tests' VM `seOS`, whose disk every test makes
/// anew. Later runs only start it, so what was saved stays. `--fresh`: a new one from a new
/// release (what was saved goes).
fn vbox_mine(fresh: bool) -> Result {
    const MINE: &str = "seOS (mine)";
    let state = || {
        let out = Command::new("VBoxManage")
            .args(["showvminfo", MINE, "--machinereadable"])
            .stderr(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())?;
        String::from_utf8_lossy(&out.stdout).lines().find_map(|l| {
            l.strip_prefix("VMState=")
                .map(|v| v.trim_matches('"').to_string())
        })
    };
    if fresh && state().is_some() {
        vbox_quiet(&["controlvm", MINE, "poweroff"]);
        while state().is_some_and(|s| s != "poweroff" && s != "aborted") {
            thread::sleep(Duration::from_millis(200));
        }
        vbox(&["unregistervm", MINE, "--delete"])?;
    }
    if state().is_none() {
        make_release()?;
        let ova = root().join(format!("target/dist/os-{VERSION}/os-{VERSION}.ova"));
        vbox(&[
            "import",
            &ova.display().to_string(),
            "--vsys",
            "0",
            "--vmname",
            MINE,
        ])?;
    }
    vbox(&["startvm", MINE])
}

/// ADR-63: the system slot's image as update records: each non-zero 4 KiB block,
/// its number first; and the slot's size in blocks.
fn sys_records(image: &[u8]) -> (Vec<u8>, u64) {
    let mut out = Vec::new();
    for (n, block) in image.chunks(update::BLOCK).enumerate() {
        if block.iter().any(|&b| b != 0) {
            out.extend_from_slice(&(n as u32).to_le_bytes());
            out.extend_from_slice(block);
            out.resize(out.len() + update::BLOCK - block.len(), 0);
        }
    }
    (out, image.len().div_ceil(update::BLOCK) as u64)
}

/// A whole bundle: the signed header, the boot image padded to a page, the system records.
fn bundle_bytes(
    version: &str,
    platform: &str,
    boot: &[u8],
    records: &[u8],
    blocks: u64,
    secret: &[u8; 32],
) -> Vec<u8> {
    let mut out = update::sign(version, platform, boot, records, blocks, secret).to_vec();
    out.extend_from_slice(boot);
    out.resize(out.len().next_multiple_of(update::BLOCK), 0);
    out.extend_from_slice(records);
    out
}

/// ADR-63: `cargo xtask update-bundle [--platform vbox|qemu-efi] [--key <file>]`:
/// the release build's boot image and system slot as an update bundle, signed with the
/// 32-byte Ed25519 secret in `<file>` (default: the development key). A bundle is for one
/// machine: the boot image carries its device tree.
fn update_bundle(platform: Platform, key: Option<&str>) -> Result {
    if platform == Platform::Qemu {
        return Err(
            "update-bundle: --platform vbox or qemu-efi (machines that boot from the disk)".into(),
        );
    }
    release_mode();
    let disk = image(platform, true, false)?;
    let dir = disk.parent().unwrap();
    let boot = fs::read(dir.join("BOOTAA64.EFI")).map_err(|e| e.to_string())?;
    let sys = fs::read(dir.join("sys.img")).map_err(|e| e.to_string())?;
    let (records, blocks) = sys_records(&sys);
    let secret: [u8; 32] = match key {
        Some(path) => fs::read(path)
            .map_err(|e| format!("{path}: {e}"))?
            .try_into()
            .map_err(|_| format!("{path}: not 32 bytes"))?,
        None => aotc::update_key()?,
    };
    let out = root().join(format!(
        "target/dist/updates/seos-{VERSION}-{}.upd",
        platform.name()
    ));
    fs::create_dir_all(out.parent().unwrap()).map_err(|e| e.to_string())?;
    let bytes = bundle_bytes(VERSION, platform.name(), &boot, &records, blocks, &secret);
    fs::write(&out, &bytes).map_err(|e| e.to_string())?;
    println!(
        "{}: seOS {VERSION} for {} ({} KB: boot image {} KB, system {} of {} blocks)",
        out.display(),
        platform.name(),
        bytes.len() / 1000,
        boot.len() / 1000,
        records.len() / update::RECORD,
        blocks
    );
    Ok(())
}

/// What a release is built with: a 256 MiB disk, the same bytes from the same sources, no
/// test files (`release`, and `update-bundle`, whose bundles carry a release).
fn release_mode() {
    let _ = DISK_SIZE_MIB.set(256);
    let _ = REPRODUCIBLE.set(true);
    // SAFETY: xtask is single-threaded here; the tools started from now on inherit these.
    unsafe {
        env::set_var("E2FSPROGS_FAKE_TIME", RELEASE_EPOCH.to_string());
        env::set_var("SOURCE_DATE_EPOCH", RELEASE_EPOCH.to_string());
    }
}

fn make_release() -> Result {
    release_mode();
    let disk = image(Platform::Vbox, true, false)?;
    let name = format!("os-{VERSION}");
    let out = root().join("target/dist").join(&name);
    let _ = fs::remove_dir_all(&out);
    let work = root().join("target/dist/ova");
    let _ = fs::remove_dir_all(&work);
    fs::create_dir_all(&out).map_err(|e| e.to_string())?;
    fs::create_dir_all(&work).map_err(|e| e.to_string())?;
    let vmdk = format!("{name}-disk1.vmdk");
    sh(Command::new("qemu-img")
        .args(["convert", "-q", "-f", "raw", "-O", "vmdk"])
        .args(["-o", "subformat=streamOptimized"])
        .arg(&disk)
        .arg(work.join(&vmdk)))?;
    fix_vmdk_cid(&work.join(&vmdk))?;
    // The firmware's variables: as VirtualBox makes them, with the boot manager's 5 s wait
    // (`Timeout`) set to 0 (support/vbox/README.md): Start to the login screen in about 1.5 s.
    let nvram = format!("{name}.nvram");
    let blob = Command::new("gzip")
        .arg("-dc")
        .arg(root().join("support/vbox/seOS.nvram.gz"))
        .output()
        .map_err(|e| e.to_string())?;
    fs::write(work.join(&nvram), blob.stdout).map_err(|e| e.to_string())?;
    let capacity = fs::metadata(&disk).map_err(|e| e.to_string())?.len();
    let ovf = format!("{name}.ovf");
    fs::write(work.join(&ovf), ovf_descriptor(&vmdk, &nvram, capacity))
        .map_err(|e| e.to_string())?;
    let sha = |p: &Path| -> Result<String> {
        use sha2::{Digest, Sha256};
        let data = fs::read(p).map_err(|e| format!("{}: {e}", p.display()))?;
        Ok(Sha256::digest(&data)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect())
    };
    let mf = format!("{name}.mf");
    let manifest = format!(
        "SHA256({ovf})= {}\nSHA256({vmdk})= {}\nSHA256({nvram})= {}\n",
        sha(&work.join(&ovf))?,
        sha(&work.join(&vmdk))?,
        sha(&work.join(&nvram))?
    );
    fs::write(work.join(&mf), manifest).map_err(|e| e.to_string())?;
    set_times(&work)?;
    // OVF 1.0: the descriptor first, then the manifest, then the files in reference order
    // (VirtualBox reads the NVRAM before the disk, as its own export orders them).
    let ova = out.join(format!("{name}.ova"));
    sh(Command::new("tar")
        .args(["--format", "ustar", "--uid", "0", "--gid", "0"])
        .args(["--uname", "root", "--gname", "root", "-cf"])
        .arg(&ova)
        .arg("-C")
        .arg(&work)
        .args([&ovf, &mf, &nvram, &vmdk]))?;
    for doc in ["RELEASE_NOTES.md", "CHANGELOG.md"] {
        fs::copy(root().join(doc), out.join(doc)).map_err(|e| format!("{doc}: {e}"))?;
    }
    fs::write(out.join("THIRD_PARTY_LICENSES.md"), third_party_licenses()?)
        .map_err(|e| e.to_string())?;
    let mut sums = String::new();
    let mut files: Vec<_> = fs::read_dir(&out)
        .map_err(|e| e.to_string())?
        .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
        .collect();
    files.sort();
    for f in &files {
        sums.push_str(&format!("{}  {f}\n", sha(&out.join(f))?));
    }
    fs::write(out.join("SHA256SUMS"), sums).map_err(|e| e.to_string())?;
    let size = fs::metadata(&ova).map_err(|e| e.to_string())?.len();
    println!("{} ({} KB, budget 20 MB)", ova.display(), size / 1000);
    println!("METRIC ova_bytes={size}");
    if size > 20_000_000 {
        return Err(format!("the OVA is {size} bytes: over 20 MB"));
    }
    Ok(())
}

/// The OVF for the release VM: VirtualBox's own format (`vbox:Machine`, from an exported VM),
/// with the README section 6 devices; serial port off (`init` adapts to the layout without it),
/// audio off, the firmware's variables. Must match kernel/vbox-arm.dts otherwise (ADR-16).
fn ovf_descriptor(vmdk: &str, nvram: &str, capacity: u64) -> String {
    format!(
        r#"<?xml version="1.0"?>
<Envelope ovf:version="1.0" xml:lang="en-US" xmlns="http://schemas.dmtf.org/ovf/envelope/1" xmlns:ovf="http://schemas.dmtf.org/ovf/envelope/1" xmlns:rasd="http://schemas.dmtf.org/wbem/wscim/1/cim-schema/2/CIM_ResourceAllocationSettingData" xmlns:vssd="http://schemas.dmtf.org/wbem/wscim/1/cim-schema/2/CIM_VirtualSystemSettingData" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:vbox="http://www.virtualbox.org/ovf/machine">
  <References>
    <File ovf:id="file1" ovf:href="{nvram}"/>
    <File ovf:id="file2" ovf:href="{vmdk}"/>
  </References>
  <DiskSection>
    <Info>List of the virtual disks used in the package</Info>
    <Disk ovf:capacity="{capacity}" ovf:diskId="vmdisk1" ovf:fileRef="file2" ovf:format="http://www.vmware.com/interfaces/specifications/vmdk.html#streamOptimized" vbox:uuid="5e05e050-0000-4000-8000-0000000000d1"/>
  </DiskSection>
  <NetworkSection>
    <Info>Logical networks used in the package</Info>
    <Network ovf:name="NAT">
      <Description>Logical network used by this appliance.</Description>
    </Network>
  </NetworkSection>
  <VirtualSystem ovf:id="seOS">
    <Info>A virtual machine</Info>
    <ProductSection>
      <Info>Meta-information about the installed software</Info>
      <Product>seOS</Product>
      <Vendor>seOS project</Vendor>
      <Version>{VERSION}</Version>
      <FullVersion>{VERSION} (MVP)</FullVersion>
    </ProductSection>
    <AnnotationSection>
      <Info>A human-readable annotation</Info>
      <Annotation>seOS {VERSION}: a small general-purpose operating system on the seL4 microkernel, written in Rust. Import, then Start: the login screen comes in seconds. Accounts: see the release notes.</Annotation>
    </AnnotationSection>
    <OperatingSystemSection ovf:id="0">
      <Info>The kind of installed guest operating system</Info>
      <Description>Other</Description>
      <vbox:OSType ovf:required="false">Other_arm64</vbox:OSType>
    </OperatingSystemSection>
    <VirtualHardwareSection>
      <Info>Virtual hardware requirements for a virtual machine</Info>
      <System>
        <vssd:ElementName>Virtual Hardware Family</vssd:ElementName>
        <vssd:InstanceID>0</vssd:InstanceID>
        <vssd:VirtualSystemIdentifier>seOS</vssd:VirtualSystemIdentifier>
        <vssd:VirtualSystemType>virtualbox-2.2</vssd:VirtualSystemType>
      </System>
      <Item>
        <rasd:Caption>1 virtual CPU</rasd:Caption>
        <rasd:Description>Number of virtual CPUs</rasd:Description>
        <rasd:ElementName>1 virtual CPU</rasd:ElementName>
        <rasd:InstanceID>1</rasd:InstanceID>
        <rasd:ResourceType>3</rasd:ResourceType>
        <rasd:VirtualQuantity>1</rasd:VirtualQuantity>
      </Item>
      <Item>
        <rasd:AllocationUnits>MegaBytes</rasd:AllocationUnits>
        <rasd:Caption>1024 MB of memory</rasd:Caption>
        <rasd:Description>Memory Size</rasd:Description>
        <rasd:ElementName>1024 MB of memory</rasd:ElementName>
        <rasd:InstanceID>2</rasd:InstanceID>
        <rasd:ResourceType>4</rasd:ResourceType>
        <rasd:VirtualQuantity>1024</rasd:VirtualQuantity>
      </Item>
      <Item>
        <rasd:Caption>NVRAM</rasd:Caption>
        <rasd:Description>NVRAM pathname</rasd:Description>
        <rasd:ElementName>NVRAM</rasd:ElementName>
        <rasd:HostResource>ovf:/file/file1</rasd:HostResource>
        <rasd:InstanceID>6</rasd:InstanceID>
        <rasd:ResourceType>32768</rasd:ResourceType>
      </Item>
      <Item>
        <rasd:Address>0</rasd:Address>
        <rasd:Caption>nvmeController0</rasd:Caption>
        <rasd:Description>NVMe Controller</rasd:Description>
        <rasd:ElementName>nvmeController0</rasd:ElementName>
        <rasd:InstanceID>3</rasd:InstanceID>
        <rasd:ResourceSubType>NVMe</rasd:ResourceSubType>
        <rasd:ResourceType>20</rasd:ResourceType>
      </Item>
      <Item>
        <rasd:AddressOnParent>0</rasd:AddressOnParent>
        <rasd:Caption>disk1</rasd:Caption>
        <rasd:Description>Disk Image</rasd:Description>
        <rasd:ElementName>disk1</rasd:ElementName>
        <rasd:HostResource>ovf:/disk/vmdisk1</rasd:HostResource>
        <rasd:InstanceID>4</rasd:InstanceID>
        <rasd:Parent>3</rasd:Parent>
        <rasd:ResourceType>17</rasd:ResourceType>
      </Item>
      <Item>
        <rasd:AutomaticAllocation>true</rasd:AutomaticAllocation>
        <rasd:Caption>Ethernet adapter on 'NAT'</rasd:Caption>
        <rasd:Connection>NAT</rasd:Connection>
        <rasd:ElementName>Ethernet adapter on 'NAT'</rasd:ElementName>
        <rasd:InstanceID>5</rasd:InstanceID>
        <rasd:ResourceType>10</rasd:ResourceType>
      </Item>
    </VirtualHardwareSection>
    <vbox:Machine ovf:required="false" version="1.20-macosx" uuid="{{5e05e050-0000-4000-8000-0000000000a1}}" name="seOS" OSType="Other_arm64" snapshotFolder="Snapshots">
      <ovf:Info>Complete VirtualBox machine configuration in VirtualBox format</ovf:Info>
      <Hardware>
        <Memory RAMSize="1024"/>
        <HID Pointing="USBTablet" Keyboard="USBKeyboard"/>
        <Display controller="QemuRamFB" VRAMSize="16"/>
        <Firmware type="EFI"/>
        <USB>
          <Controllers>
            <Controller name="xHCI" type="XHCI"/>
          </Controllers>
        </USB>
        <Network>
          <Adapter slot="0" enabled="true" type="virtio">
            <NAT localhost-reachable="true">
              <Forwarding name="http" proto="1" hostip="127.0.0.1" hostport="8080" guestport="80"/>
              <Forwarding name="https" proto="1" hostip="127.0.0.1" hostport="8443" guestport="8443"/>
              <Forwarding name="ssh" proto="1" hostip="127.0.0.1" hostport="2222" guestport="22"/>
            </NAT>
          </Adapter>
        </Network>
        <UART>
          <Port slot="0" enabled="false" IOAddress="0x3f8" IRQ="4" hostMode="Disconnected"/>
        </UART>
        <AudioAdapter enabled="false"/>
        <StorageControllers>
          <StorageController name="NVMe" type="NVMe" PortCount="1" useHostIOCache="false" Bootable="true">
            <AttachedDevice type="HardDisk" hotpluggable="false" port="0" device="0">
              <Image uuid="{{5e05e050-0000-4000-8000-0000000000d1}}"/>
            </AttachedDevice>
          </StorageController>
        </StorageControllers>
      </Hardware>
      <Platform architecture="ARM">
        <Chipset type="ARMv8Virtual"/>
        <CPU/>
        <arm>
          <CPU/>
        </arm>
      </Platform>
    </vbox:Machine>
  </VirtualSystem>
</Envelope>
"#
    )
}

/// Every crate built into the system, with its licence (from `cargo metadata`'s package
/// list), and the material that is not a crate.
fn third_party_licenses() -> Result<String> {
    let out = cargo()
        .args(["tree", "--workspace", "-e", "normal", "--prefix", "none"])
        .args(["--format", "{p}\t{l}"])
        .current_dir(root())
        .output()
        .map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut rows: Vec<&str> = text
        .lines()
        .filter(|l| !l.contains("(/") && !l.contains("(*)") && l.contains('\t'))
        .collect();
    rows.sort();
    rows.dedup();
    let mut md = format!(
        "# Third-party licences in seOS {VERSION}\n\n\
         ## Not crates\n\n\
         | Material | Licence |\n|---|---|\n\
         | seL4 microkernel (in the boot image) | GPL-2.0-only; source: https://github.com/seL4/seL4 at the version pinned in `kernel/` |\n\
         | seL4 elfloader (`BOOTAA64.EFI`) | BSD-2-Clause (seL4_tools) |\n\
         | GNU Unifont 17.0.05 subset (`crates/font`) | SIL OFL 1.1 |\n\n\
         ## Crates (name, version, licence)\n\n| Crate | Licence |\n|---|---|\n"
    );
    for r in rows {
        let (p, l) = r.split_once('\t').unwrap_or((r, ""));
        md.push_str(&format!("| {p} | {l} |\n"));
    }
    Ok(md)
}

fn image(platform: Platform, release: bool, selftest: bool) -> Result<PathBuf> {
    let loader = build(platform, release, selftest)?;
    let dir = root().join("target").join(platform.name());
    let efi = dir.join("BOOTAA64.EFI");
    sh(Command::new(format!("{}objcopy", cross_prefix()?))
        .args(["-O", "binary"])
        .arg(&loader)
        .arg(&efi))?;
    let disk = dir.join("disk.img");
    disk_image(&disk, Some((&efi, platform)))?;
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
        // Only this Mac reaches the guest's web server, not the whole network.
        "--natpf1=http,tcp,127.0.0.1,8080,,80",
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
    let disk = image(Platform::Vbox, release, selftest)?;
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
    // 8443 for httpd --tls; 18481 and 18482 for the firewall test.
    for (name, rule) in [
        ("http", "http,tcp,127.0.0.1,8080,,80"),
        ("https", "https,tcp,127.0.0.1,8443,,8443"),
        ("ssh", "ssh,tcp,127.0.0.1,2222,,22"),
        ("fwtest", "fwtest,tcp,127.0.0.1,18481,,81"),
        ("fwtest2", "fwtest2,tcp,127.0.0.1,18482,,82"),
    ] {
        vbox_quiet(&["modifyvm", VM, "--natpf1", "delete", name]);
        vbox(&["modifyvm", VM, "--natpf1", rule])?;
    }
    nic_trace(true)?;
    vbox(&["startvm", VM, "--type", kind.unwrap_or("gui")])?;
    println!("serial console: nc 127.0.0.1 {VBOX_SERIAL_PORT}");
    Ok(())
}

/// Boots the VM headless and runs the boot test and the demo over its serial port, with
/// console input (the VirtualBox check), then the power button test. The output goes
/// to logs/ (`log_dir`).
fn vbox_test() -> Result {
    SESSION_SECS.store(DEMO_TIMEOUT.as_secs(), Ordering::Relaxed);
    tls_server()?;
    let start = Instant::now();
    let (typed, junk) = (typed_input(), junk_input());
    let log = vbox_session(
        "vbox-demo",
        Some(true),
        &demo_steps(
            &typed,
            &junk,
            if headless() {
                headless_usb_steps(Target::Vbox)
            } else {
                vbox_usb_steps()
            },
            Vec::new(),
            Vec::new(),
        ),
    )?;
    if !headless() {
        check_desktop_ram(&log)?;
        check_window_moves(&log)?;
    }
    check_clock(&log)?;
    check_df(&log)?;
    check_usb_ready(&log)?;
    check_keygen(&log)?;
    for (k, v) in metrics(&log) {
        println!("{k}={v}");
    }
    println!("vbox test: PASS ({:.1}s)", start.elapsed().as_secs_f64());
    // The VM's disk, converted back to raw, holds the demo's file and passes the host's fsck.
    let note = vbox_host_check("/docs/note.txt")?;
    if note != "xin chao\n" {
        return Err(format!("/docs/note.txt on the VM's disk holds {note:?}"));
    }
    println!("disk check on the host: PASS (e2fsck clean, /docs/note.txt read back)");
    let press = || vbox(&["controlvm", VM, "acpipowerbutton"]);
    vbox_session("vbox-power-button", None, &power_button_steps(&press))?;
    println!("power button test: PASS");
    // `vbox_session` ends with `controlvm poweroff`, a power cut.
    power_cut_during_writes(
        &|name, steps| vbox_session(&format!("vbox-{name}"), None, steps).map(drop),
        &vbox_host_check,
    )?;
    // ADR-61: VirtualBox has no hardware watchdog, the software one resets it.
    watchdog_tests(
        &|name, steps| vbox_session(&format!("vbox-{name}"), None, steps).map(drop),
        false,
    )?;
    update_tests(
        &|name, steps| vbox_session(&format!("vbox-{name}"), None, steps).map(drop),
        &vbox_host_check,
    )
}

/// ADR-60, 45 (ADR-61): `init` hangs (test builds), so `svcmgr`'s next call to it
/// never returns and nobody feeds the watchdogs: the software one resets the machine 45 s
/// later; with it stopped (`wdtest hw`, `hardware`: QEMU), the hardware one within its minute.
/// The machine boots again to the login prompt.
fn watchdog_tests(run: &dyn Fn(&str, &[Step]) -> Result, hardware: bool) -> Result {
    let cases = [
        ("watchdog", "wdtest\r", 40..56),
        ("watchdog-hw", "wdtest hw\r", 56..75),
    ];
    for (name, cmd, after) in cases.into_iter().take(if hardware { 2 } else { 1 }) {
        let hung = std::sync::Mutex::new(None::<Instant>);
        let took = std::sync::Mutex::new(Duration::ZERO);
        let mark = || {
            *hung.lock().unwrap() = Some(Instant::now());
            Ok(())
        };
        let measure = || {
            *took.lock().unwrap() = hung.lock().unwrap().map_or(Duration::ZERO, |t| t.elapsed());
            Ok(())
        };
        run(
            name,
            &[
                Step::Expect("login: "),
                Step::Send("root\r"),
                Step::Expect("Password: "),
                Step::Send("root-pw\r"),
                Step::Expect("/root> "),
                Step::Send(cmd),
                Step::Expect("init hangs now"),
                Step::Do(&mark),
                Step::Expect("ELF-loader started"),
                Step::Do(&measure),
                Step::Expect("login: "),
            ],
        )?;
        let s = took.lock().unwrap().as_secs();
        if !after.contains(&s) {
            return Err(format!(
                "{name}: the reset came {s} s after init hung (expected {after:?} s)"
            ));
        }
        println!("{name} test: PASS (init hung; reset after {s} s, at the login prompt again)");
    }
    Ok(())
}

/// `host_check` on the VM's disk, converted to raw.
fn vbox_host_check(path: &str) -> Result<String> {
    let raw = root().join("target/vbox/disk-after.img");
    let _ = fs::remove_file(&raw);
    let (raw_s, vdi) = (
        raw.display().to_string(),
        root().join("target/vbox/disk.vdi").display().to_string(),
    );
    vbox(&["clonemedium", "disk", &vdi, &raw_s, "--format", "RAW"])?;
    let got = host_check(&raw, path);
    vbox_quiet(&["closemedium", "disk", &raw_s]);
    got
}

/// the first release script (`docs/demo/mvp-script.md`) on a VM imported from `ova`, as a user
/// gets it. The VM `seOS` is replaced by the imported one, and deleted at the end (`vbox-test`
/// makes its own again).
/// 1. As shipped (no serial port): Start to the login screen (budget 5 s), the screen against
///    its reference, then the power button: the VM is Powered Off.
/// 2. With the serial port on (to drive and check it): the ten steps, ending with Shut down in
///    the desktop's menu; started again, the saved files are there.
fn vbox_ova_test(ova: &Path) -> Result {
    host_server()?;
    if vm_info("VMState").is_some() {
        vbox_quiet(&["controlvm", VM, "poweroff"]);
        while vm_info("VMState").is_some_and(|s| s != "poweroff" && s != "aborted") {
            thread::sleep(Duration::from_millis(200));
        }
        vbox(&["unregistervm", VM, "--delete"])?;
    }
    let t = Instant::now();
    vbox(&[
        "import",
        &ova.display().to_string(),
        "--vsys",
        "0",
        "--vmname",
        VM,
    ])?;
    println!("METRIC ova_import_ms={}", t.elapsed().as_millis());
    // Step 1: Start → the login screen, without any serial port.
    let t = Instant::now();
    vbox(&["startvm", VM, "--type", "headless"])?;
    let wait_login = "import time\n\
         d = s.console.display\n\
         t = time.time()\n\
         found = False\n\
         while time.time() - t < 60 and not found:\n    \
         try:\n        \
         w, h, _, _, _, _ = d.getScreenResolution(0)\n        \
         if w == 1920:\n            \
         px = bytes(d.takeScreenShotToArray(0, w, h, m.constants.BitmapFormat_BGR0))\n            \
         i = (450 * w + 960) * 4\n            \
         found = (px[i + 2], px[i + 1], px[i]) == (0xfc, 0xf6, 0xe9)\n    \
         except Exception:\n        \
         pass\n    \
         time.sleep(0.05)\n\
         assert found, 'no login screen in 60 s'";
    let mut waited = vbox_python(wait_login);
    for _ in 0..20 {
        // The session lock fails while the VM is still powering on.
        if waited.is_ok() {
            break;
        }
        thread::sleep(Duration::from_millis(100));
        waited = vbox_python(wait_login);
    }
    waited?;
    let ms = t.elapsed().as_millis();
    println!("METRIC vbox_start_to_login_ms={ms} (budget 5000)");
    check_screen("vbox", "login")?;
    vbox_idle_cpu()?;
    vbox(&["controlvm", VM, "acpipowerbutton"])?;
    let off = Instant::now();
    while vm_info("VMState").is_some_and(|s| s != "poweroff") {
        if off.elapsed() > Duration::from_secs(30) {
            return Err("the power button did not power the VM off in 30 s".into());
        }
        thread::sleep(Duration::from_millis(200));
    }
    println!(
        "power button: Powered Off after {} ms",
        off.elapsed().as_millis()
    );
    if ms > 5000 {
        return Err(format!("Start to the login screen took {ms} ms: over 5 s"));
    }
    // Step 2: the first release script, driven through the serial port.
    vbox(&["modifyvm", VM, "--uart1", "0x3f8", "4"])?;
    vbox(&[
        "modifyvm",
        VM,
        "--uart-mode1",
        "tcpserver",
        VBOX_SERIAL_PORT,
    ])?;
    let log = vbox_session("mvp", None, &mvp_steps(Target::Vbox))?;
    check_desktop_ram(&log)?;
    // No window-move check: a release build prints no METRIC lines; `test` and
    // `vbox-test` check it on test builds.
    vbox_session("mvp-again", None, &mvp_again_steps())?;
    println!("MVP script on the OVA: PASS");
    vbox(&["unregistervm", VM, "--delete"])
}

/// The ten steps of the first release script (`docs/demo/mvp-script.md`) on a release system, driven
/// through the serial console and the USB keyboard and tablet.
fn mvp_steps(t: Target) -> Vec<Step<'static>> {
    let mut steps = vec![
        // 2. alice logs in; a wrong password is refused. (First login: a new password.)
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
        // 3. The desktop: taskbar, clock, the menu button.
        pause(1000),
        screen(t.name(), "mvp-desktop"),
    ];
    if t == Target::Vbox {
        // README budget: the Mac's CPU while the VM idles at the desktop.
        steps.push(Step::Do(&vbox_idle_cpu));
    }
    // 4. Terminal: files, pipes, redirection, processes (output into a file read back here).
    steps.extend(open_app(t, 0));
    steps.push(type_text(
        t,
        "mkdir work; cd work; echo hi > a.txt; cp a.txt b.txt; mv b.txt c.txt; rm c.txt\n",
    ));
    steps.push(type_text(
        t,
        "ls | grep txt > /tmp/s4; cat a.txt >> /tmp/s4; ps >> /tmp/s4; kill 99999 2> /tmp/k\n",
    ));
    steps.extend([
        Step::Send("cat /tmp/s4 /tmp/k\r"),
        Step::Expect("a.txt"),
        Step::Expect("hi"),
        Step::Expect("session"),
        Step::Expect("no such process"),
        Step::Expect("> "),
    ]);
    // 5. Text Editor: write and save; File Manager shows the file.
    steps.extend(open_app(t, 1));
    steps.extend([
        type_text(t, "xin chao seOS\n"),
        ctrl_s(t),
        type_text(t, "ghichu.txt\n"),
    ]);
    steps.extend(check_file("/home/alice/ghichu.txt", "xin chao seOS"));
    steps.extend(open_app(t, 2));
    steps.push(screen(t.name(), "mvp-files"));
    // 6. The network through NAT: ping, and a web page fetched from the host.
    steps.extend([
        Step::Send("ping -c 2 10.0.2.2\r"),
        Step::Expect("2 received"),
        Step::Expect("> "),
        Step::Send("fetch -o /tmp/page http://10.0.2.2:18081/bytes/1000 && wc -c < /tmp/page\r"),
        Step::Expect("1000"),
        Step::Expect("> "),
        // 7. A program that crashes, one that eats its memory: only they end.
        Step::Send("crash\r"),
        Step::Expect("data access fault"),
        Step::Expect("> "),
        Step::Send("hog 15\r"),
        Step::Expect("hog: out of memory after"),
        Step::Expect("> "),
        Step::Send("echo still running\r"),
        Step::Expect("still running"),
        Step::Expect("> "),
        // 8. bob's file: permission denied.
        Step::Send("cat /home/bob/notes.txt\r"),
        Step::Expect("permission denied"),
        Step::Expect("> "),
        // 9. System Info; RAM within budget (also `free`); windows move at 60 fps.
        Step::Send("echo DESKTOP_RAM; free\r"),
        Step::Expect("DESKTOP_RAM"),
        Step::Expect(" KiB"),
        Step::Expect("> "),
    ]);
    steps.extend(open_app(t, 3));
    // System Info is the fourth window here: content at (200, 168), its title bar 26 px above.
    const AROUND: &[(u32, u32)] = &[(500, 155), (800, 400), (1100, 600), (500, 155)];
    steps.extend([
        drag(t, AROUND),
        // 10. Shut down from the menu: the VM powers off.
        click(t, 1870, 1063),
        click(t, 1750, 1025),
        Step::Off,
    ]);
    steps
}

/// Step 10, after starting again: alice's files are still there.
fn mvp_again_steps() -> Vec<Step<'static>> {
    vec![
        Step::Expect("login: "),
        Step::Send("alice\r"),
        Step::Expect("Password: "),
        Step::Send("alice-pw\r"),
        Step::Expect("/home/alice> "),
        Step::Send("cat ghichu.txt work/a.txt\r"),
        Step::Expect("xin chao seOS"),
        Step::Expect("hi"),
        Step::Expect("> "),
    ]
}

/// Starts the VM headless (rebuilding its disk when `rebuild`) and runs `steps` on its serial
/// port. The VM is powered off afterwards in any case.
/// `rebuild`: `Some(selftest)` makes a fresh disk first (a test build or not); `None` boots the
/// disk as it is.
fn vbox_session(log: &str, rebuild: Option<bool>, steps: &[Step]) -> Result<String> {
    if let Some(selftest) = rebuild {
        vbox_run(false, Some("headless"), selftest)?;
    } else {
        nic_trace(true)?;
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
    // VirtualBox's own log (its NAT, its devices) beside ours: it keeps only the last four
    // runs, and the guest cannot see why the NAT reached nothing outside (3 runs in 102).
    if let Some(dir) = vm_info("LogFldr") {
        let _ = fs::copy(
            Path::new(&dir).join("VBox.log"),
            log_dir().join(format!("{log}-VBox.log")),
        );
    }
    // The card's traffic is evidence for a failure only (a full run writes hundreds of MB).
    let trace = log_dir().join("vbox-nic.pcap");
    if result.is_ok() {
        let _ = fs::remove_file(&trace);
    } else if trace.exists() {
        let _ = fs::rename(&trace, log_dir().join(format!("{log}-nic.pcap")));
    }
    nic_trace(false)?;
    result
}

/// VirtualBox records the first card's frames on the host side (`vbox-nic.pcap`
/// in the log directory), to tell a fetch that never reached the host (2 runs in 47, nothing in
/// `host-server.log`) from a guest that never sent it. Off again once the session ends.
fn nic_trace(on: bool) -> Result {
    let file = log_dir().join("vbox-nic.pcap").display().to_string();
    let mut args = vec!["modifyvm", VM, "--nictrace1", if on { "on" } else { "off" }];
    if on {
        // VirtualBox will not create the directory (soak reached here before anything wrote it).
        fs::create_dir_all(log_dir()).map_err(|e| e.to_string())?;
        args.extend(["--nictracefile1", &file]);
    }
    vbox(&args)
}

/// The reply times in `ping`'s output (`time=0.080 ms`), in µs from its three decimals.
fn ping_times(text: &str) -> Vec<u64> {
    let us = |t: &str| {
        let (ms, frac) = t.split_once('.').unwrap_or((t, "0"));
        ms.parse::<u64>().unwrap_or(u64::MAX).saturating_mul(1000)
            + frac.parse::<u64>().unwrap_or(0)
    };
    text.split("time=")
        .skip(1)
        .filter_map(|r| r.split_once(" ms").map(|(t, _)| us(t)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ping_times_reads_every_reply() {
        let out = "PING 10.0.2.2 (10.0.2.2)\r\nreply from 10.0.2.2: seq=1 time=0.080 ms\r\n\
                   reply from 10.0.2.2: seq=2 time=7.887 ms\r\nreply from 10.0.2.2: seq=3 time=12.000 ms\r\n";
        assert_eq!(ping_times(out), [80, 7887, 12000]);
        assert!(ping_times("no reply").is_empty());
    }

    #[test]
    fn fetch_metrics_keeps_the_fastest_handshake() {
        let out = "fetch: connected to 10.0.2.2:18443 (10.0.2.2:18443) in 14807 us\n\
                   fetch: body in 90 us, 0 MB/s\n\
                   fetch: connected to 10.0.2.2:18443 (10.0.2.2:18443) in 1789 us\n\
                   fetch: body in 80 us, 0 MB/s\n\
                   fetch: connected to 10.0.2.2:18443 (10.0.2.2:18443) in 2139 us\n\
                   fetch: body in 330000 us, 60 MB/s\n\
                   fetch: connected to localhost:80 (127.0.0.1:80) in 300 us\n\
                   fetch: body in 25000 us, 320 MB/s\n";
        let m = fetch_metrics(out);
        let get = |k: &str| m.iter().find(|(n, _)| n == k).map(|(_, v)| *v);
        assert_eq!(get("tls_connect_us"), Some(1789));
        assert_eq!(get("https_mbps"), Some(60));
        assert_eq!(get("wasm_http_mbps"), Some(320));
        assert_eq!(m.iter().filter(|(n, _)| n == "https_mbps").count(), 1);
    }

    #[test]
    fn reads_cpu_lines() {
        let out = "/root> cpubench\r\nCPU native lz us=200 sum=00ff\r\n\
                   CPU wasmi lz us=2500 sum=00ff\r\nCPU aot-fuel lz us=300 sum=00ff\r\n";
        let m = cpu_metrics(out).unwrap();
        let get = |k: &str| m.iter().find(|(n, _)| n == k).map(|&(_, v)| v);
        assert_eq!(get("cpu_lz_native_us"), Some(200));
        assert_eq!(get("wasm_cpu_ratio_lz_pct"), Some(1250));
        assert_eq!(get("aot_fuel_cpu_ratio_lz_pct"), Some(150));
        // A different checksum is a miscompiled kernel.
        assert!(cpu_metrics("CPU native lz us=1 sum=01\nCPU wasmi lz us=2 sum=02\n").is_err());
    }

    #[test]
    fn compares_screens() {
        let a = b"P6\n2 1\n255\n\x00\x00\x00\xff\xff\xff".to_vec();
        let mut b = a.clone();
        assert_eq!(ppm_diff(&a, &b), Ok((0, 2)));
        b[11] = 0x10; // within the noise allowed
        b[14] = 0x00;
        assert_eq!(ppm_diff(&a, &b), Ok((1, 2)));
        assert!(ppm_diff(&a, b"P6\n1 1\n255\n\x00\x00\x00").is_err());
    }

    #[test]
    fn reads_desktop_ram() {
        let out = "x\r\nDESKTOP_RAM\r\n       total         used         free\r\n   262144 KiB     34000 KiB   228144 KiB\r\n";
        assert_eq!(desktop_ram(out), Some(34000 << 10));
    }

    #[test]
    fn parses_metrics() {
        let out = "noise\nMETRIC a_us=12\r\nMETRIC bad=x\n METRIC b=3\n/root> METRIC c=4\n";
        assert_eq!(
            metrics(out),
            vec![("a_us".into(), 12), ("b".into(), 3), ("c".into(), 4)]
        );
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
        let disk = gpt(
            sectors,
            &[
                (ESP_TYPE, "EFI", 2048, 3000),
                (DATA_TYPE, "seos-data", 3001, sectors - 34),
            ],
        );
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

/// it on QEMU (`-m 256M`, as CI): `stress` (10,000 programs, 100 open files, the disk
/// filled and emptied, 1,000 TCP connections), with free memory back within 2 %; then each
/// IPC server fuzzed for `fuzz_secs` by an ordinary user; then text mode in `-m 128M`.
/// one boot (QEMU, release build), then `line` run `n` times as root; every line
/// that reports a failure, and `net`'s DNS notes, are printed with their counts. For failures
/// too rare to catch in `test` (a DNS lookup failing in 2 runs of 39).
fn repeat(n: usize, line: &str) -> Result {
    let loader = build(Platform::Qemu, true, false)?;
    host_server()?;
    disk_image(&qemu_disk(), None)?;
    SESSION_SECS.store(600 + 15 * n as u64, Ordering::Relaxed);
    let cmd = format!("{line}; echo repeat-done\r");
    let mut steps = vec![
        Step::Expect("login: "),
        Step::Send("root\r"),
        Step::Expect("Password: "),
        Step::Send("root\r"),
        Step::Expect("New password: "),
        Step::Send("root-pw\r"),
        Step::Expect("Retype new password: "),
        Step::Send("root-pw\r"),
        Step::Expect("/root> "),
    ];
    for _ in 0..n {
        steps.extend([
            Step::Send(&cmd),
            Step::Expect("repeat-done"),
            Step::Expect("> "),
        ]);
    }
    let out = boot("repeat", &loader, &steps);
    SESSION_SECS.store(BOOT_TIMEOUT.as_secs(), Ordering::Relaxed);
    let out = out?;
    let mut seen: Vec<(String, usize)> = Vec::new();
    for l in out.lines().map(str::trim_end).filter(|l| {
        ["not found", "timed out", "refused", "error", "net: dns:"]
            .iter()
            .any(|w| l.contains(w))
    }) {
        match seen.iter_mut().find(|s| s.0 == l) {
            Some(s) => s.1 += 1,
            None => seen.push((l.to_string(), 1)),
        }
    }
    println!("repeat: {n} runs of {line:?}");
    for (l, k) in &seen {
        println!("{k:>5}  {l}");
    }
    Ok(())
}

fn stress(fuzz_secs: u64) -> Result {
    let loader = build(Platform::Qemu, true, false)?;
    host_server()?;
    disk_image(&qemu_disk(), None)?;
    SESSION_SECS.store(1800 + 6 * fuzz_secs, Ordering::Relaxed);
    let fuzz: Vec<String> = ["init", "devices", "fs", "net", "ui"]
        .iter()
        .enumerate()
        .map(|(i, s)| format!("fuzz {s} {fuzz_secs} {}\r", 1000 + i))
        .collect();
    let mut steps = vec![
        Step::Expect("login: "),
        Step::Send("root\r"),
        Step::Expect("Password: "),
        Step::Send("root\r"),
        Step::Expect("New password: "),
        Step::Send("root-pw\r"),
        Step::Expect("Retype new password: "),
        Step::Send("root-pw\r"),
        Step::Expect("/root> "),
        // A small run first, so caches and pools that grow once are grown.
        Step::Send("stress 100\r"),
        Step::Expect("stress: done"),
        Step::Expect("> "),
        Step::Send("echo FREE_BEFORE; free\r"),
        Step::Expect("FREE_BEFORE"),
        Step::Expect(" KiB"),
        Step::Expect("> "),
        Step::Send("stress\r"),
        Step::Expect("stress: done"),
        Step::Expect("> "),
        Step::Send("echo FREE_AFTER; free\r"),
        Step::Expect("FREE_AFTER"),
        Step::Expect(" KiB"),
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
    ];
    for (cmd, name) in fuzz.iter().zip(["init", "devices", "fs", "net", "ui"]) {
        steps.push(Step::Send(cmd));
        steps.push(Step::Expect(match name {
            "init" => "FUZZ init: ",
            "devices" => "FUZZ devices: ",
            "fs" => "FUZZ fs: ",
            "net" => "FUZZ net: ",
            _ => "FUZZ ui: ",
        }));
        steps.push(Step::Expect("> "));
    }
    steps.extend([Step::Send("svc\r"), Step::Expect("> ")]);
    let out = boot("stress", &loader, &steps);
    SESSION_SECS.store(BOOT_TIMEOUT.as_secs(), Ordering::Relaxed);
    let out = out?;
    for l in out
        .lines()
        .filter(|l| l.starts_with("stress: ") || l.starts_with("fuzz "))
    {
        println!("{}", l.trim_end());
    }
    let (b_used, b_free) = free_after(&out, "FREE_BEFORE").ok_or("no FREE_BEFORE")?;
    let (a_used, a_free) = free_after(&out, "FREE_AFTER").ok_or("no FREE_AFTER")?;
    println!("memory: free {b_free} KiB before, {a_free} KiB after; used {b_used} -> {a_used} KiB");
    let mut failed: Vec<String> = Vec::new();
    if a_free + b_free / 50 < b_free {
        failed.push(format!(
            "free memory down by more than 2 % ({b_free} -> {a_free} KiB)"
        ));
    }
    for name in ["init", "devices", "fs", "net", "ui"] {
        if !out.contains(&format!("FUZZ {name}: PASS")) {
            failed.push(format!("fuzz {name}"));
        }
    }
    // -m 128M, text only (the README's "should have"): demo steps 2, 4, 7, 8, 10 on the serial console.
    QEMU_MIB.store(128, Ordering::Relaxed);
    let small = build(Platform::Qemu, true, false);
    disk_image(&qemu_disk(), None)?;
    let tiny = small.and_then(|loader| {
        boot_with(
            "small-128m",
            qemu_test(&loader),
            &[
                Step::Expect("login: "),
                Step::Send("alice\r"),
                Step::Expect("Password: "),
                Step::Send("alice\r"),
                Step::Expect("New password: "),
                Step::Send("alice-pw\r"),
                Step::Expect("Retype new password: "),
                Step::Send("alice-pw\r"),
                Step::Expect("/home/alice> "),
                Step::Send("mkdir w; echo hi > w/a.txt; ls w | grep txt; cat w/a.txt; ps\r"),
                Step::Expect("a.txt"),
                Step::Expect("hi"),
                Step::Expect("> "),
                Step::Send("crash\r"),
                Step::Expect("data access fault"),
                Step::Expect("> "),
                Step::Send("hog 15\r"),
                Step::Expect("hog: out of memory after"),
                Step::Expect("> "),
                Step::Send("cat /home/bob/notes.txt\r"),
                Step::Expect("permission denied"),
                Step::Expect("> "),
                Step::Send("exit\r"),
                Step::Expect("login: "),
                Step::Send("root\r"),
                Step::Expect("Password: "),
                Step::Send("root\r"),
                Step::Expect("New password: "),
                Step::Send("root-pw\r"),
                Step::Expect("Retype new password: "),
                Step::Send("root-pw\r"),
                Step::Expect("/root> "),
                Step::Send("echo SMALL_RAM; free; shutdown\r"),
                Step::Expect("SMALL_RAM"),
                Step::Expect(" KiB"),
                Step::Off,
            ],
        )
    });
    QEMU_MIB.store(QEMU_MEM_MIB, Ordering::Relaxed);
    match tiny {
        Ok(out) => println!(
            "-m 128M text mode: PASS ({} KiB used)",
            free_after(&out, "SMALL_RAM").map_or(0, |(u, _)| u)
        ),
        Err(e) => failed.push(format!("-m 128M: {e}")),
    }
    if failed.is_empty() {
        println!("STRESS: PASS");
        Ok(())
    } else {
        Err(format!("STRESS: FAIL: {}", failed.join("; ")))
    }
}

/// it, ADR-28: the Mac's CPU while seOS idles, over 30 s. Two numbers: the whole VM
/// process, and seOS's share, the time its virtual CPU ran (VirtualBox's counter
/// `/TM/CPU/00/cNsExecuting`: seOS's code and the exits it causes). The rest is VirtualBox's
/// own (its ramfb redraws the whole screen 50 times a second). The budget, 2 % of a core,
/// applies to seOS's share.
fn vbox_idle_cpu() -> Result {
    let pgrep = Command::new("pgrep")
        .args(["-f", &format!("VBoxHeadless --comment {VM} ")])
        .output()
        .map_err(|e| e.to_string())?;
    let pid = String::from_utf8_lossy(&pgrep.stdout)
        .split_whitespace()
        .next()
        .ok_or("no VBoxHeadless process")?
        .to_string();
    // `ps -o time`: [[DD-]HH:]MM:SS.cc of CPU used so far.
    let cpu = || -> Result<f64> {
        let out = Command::new("ps")
            .args(["-o", "time=", "-p", &pid])
            .output()
            .map_err(|e| e.to_string())?;
        let text = String::from_utf8_lossy(&out.stdout);
        let secs = text
            .trim()
            .split(':')
            .try_fold(0.0, |acc, part| part.parse::<f64>().map(|v| acc * 60.0 + v))
            .map_err(|_| format!("ps time: {text:?}"))?;
        Ok(secs)
    };
    let executing = || -> Result<f64> {
        let out = Command::new("VBoxManage")
            .args([
                "debugvm",
                VM,
                "statistics",
                "--pattern",
                "/TM/CPU/00/cNsExecuting",
            ])
            .output()
            .map_err(|e| e.to_string())?;
        let text = String::from_utf8_lossy(&out.stdout);
        let ns: u64 = text
            .split("val=\"")
            .nth(1)
            .and_then(|v| v.split('"').next())
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| format!("no cNsExecuting in {text:?}"))?;
        Ok(ns as f64 / 1e9)
    };
    let (c0, e0, t0, w0) = (
        cpu()?,
        executing()?,
        Instant::now(),
        std::time::SystemTime::now(),
    );
    thread::sleep(Duration::from_secs(30));
    let (c1, e1) = (cpu()?, executing()?);
    let secs = t0.elapsed().as_secs_f64();
    // A Mac that slept pauses the VM (`HostSuspend`): the numbers would mean nothing.
    let wall = w0.elapsed().map_or(secs, |d| d.as_secs_f64());
    if wall > secs + 2.0 {
        return Err("the Mac slept during the idle CPU measurement; run the test again".into());
    }
    let total = (c1 - c0) * 100.0 / secs;
    let seos = (e1 - e0) * 100.0 / secs;
    println!("METRIC vbox_idle_host_cpu_percent={total:.2} (VirtualBox included; ADR-28)");
    println!("METRIC seos_idle_cpu_percent={seos:.2} (budget 2)");
    if seos > 2.0 {
        return Err(format!(
            "idle seOS uses {seos:.2} % of a host CPU: over 2 %"
        ));
    }
    Ok(())
}

/// it soak on the VirtualBox dev VM (release build): `minutes` of random work by
/// `soak` on the serial shell, while a Terminal on the desktop gets random pointer moves, clicks
/// and typing (never on the taskbar, so nothing logs out or powers off).
/// `hours` of `soak` on a QEMU test build (root may end a service there)
/// with a random service, driver or WebAssembly module killed every 5 minutes (`soak … chaos`).
/// Passes on `SOAK: PASS`: no data error, every service back each time, memory given back.
fn chaos(hours: u64) -> Result {
    WATCHDOG_PAUSE.store(true, Ordering::Relaxed);
    let secs = hours * 3600;
    let out = long_run("chaos", secs, &format!("soak {secs} 38 chaos"), "SOAK: ")?;
    // The crashes, and soak's summary at the end.
    let lines: Vec<&str> = out.lines().filter(|l| l.contains("chaos:")).collect();
    for line in &lines {
        println!("{}", line.trim_end());
    }
    for line in out
        .lines()
        .filter(|l| l.contains("soak: ") && !l.contains(" min, "))
    {
        println!("{}", line.trim_end());
    }
    // A step stuck and freed later still fails (soak names it: `soak: stuck: ...`).
    for line in out.lines().filter(|l| l.contains("soak: stuck")) {
        println!("{}", line.trim_end());
    }
    if !out.contains("SOAK: PASS") || out.contains("soak: stuck") {
        return Err("chaos: SOAK: FAIL (see the log)".into());
    }
    println!("CHAOS {hours} h: PASS");
    Ok(())
}

/// `chaos-one <service> <minutes> <every s>`: soak killing that one service every
/// few seconds, to reproduce in minutes what `chaos` met once in hours.
fn chaos_one(service: &str, minutes: u64, every: u64) -> Result {
    WATCHDOG_PAUSE.store(true, Ordering::Relaxed);
    // svcmgr stops a service that ended 5 times in a minute (by design): a test that kills
    // more often only meets that.
    if every < 13 {
        return Err("chaos-one: every must be 13 s or more (svcmgr's 5 ends in a minute)".into());
    }
    let secs = minutes * 60;
    let out = long_run(
        "chaos-one",
        secs,
        &format!("soak {secs} 38 chaos={service}:{every}"),
        "SOAK: ",
    )?;
    for line in out
        .lines()
        .filter(|l| l.contains("soak: ") && !l.contains(" min, "))
    {
        println!("{}", line.trim_end());
    }
    if !out.contains("SOAK: PASS") || out.contains("soak: stuck") {
        return Err("chaos-one: SOAK: FAIL (see the log)".into());
    }
    println!("CHAOS-ONE {service} every {every} s, {minutes} min: PASS");
    Ok(())
}

/// `timers <minutes> [--tcg]`: the guest idles in short sleeps of random length;
/// every sleep's lateness, and how often `devices`' PL031 backup had to wake its timer (a
/// missed timer interrupt). Run on HVF and on TCG, it says which layer misses them.
fn timers(minutes: u64, tcg: bool) -> Result {
    WATCHDOG_PAUSE.store(true, Ordering::Relaxed);
    TCG.store(tcg, Ordering::Relaxed);
    let secs = minutes * 60;
    let out = long_run("timers", secs, &format!("timers {secs}"), "TIMERS: ");
    TCG.store(false, Ordering::Relaxed);
    let out = out?;
    for line in out.lines().filter(|l| l.contains("timers: ")) {
        println!("{}", line.trim_end());
    }
    if !out.contains("TIMERS: PASS") {
        return Err("timers: FAIL (see the log)".into());
    }
    println!(
        "TIMERS {minutes} min ({}): PASS",
        if tcg { "TCG" } else { "HVF" }
    );
    Ok(())
}

/// A fresh QEMU disk, root's first login, then `cmd` for about `secs`, until it prints `done`
/// and the prompt. A console silent for 3 minutes fails at once (`hang_capture`, then ssh).
fn long_run(log: &str, secs: u64, cmd: &str, done: &'static str) -> Result<String> {
    host_server()?;
    // Without the self-tests on TCG: their timing bounds are for a hardware-run vCPU (the
    // time slice measured 15.06 ms there, over the 15 ms bound).
    let tcg = TCG.load(Ordering::Relaxed);
    let loader = build(Platform::Qemu, false, !tcg)?;
    // A fresh disk, as every suite's (an older one may be another file system, or full).
    disk_image(&qemu_disk(), None)?;
    // Short until the command runs: a failed login fails in minutes, not after the whole night.
    // TCG boots many times slower.
    let login = if tcg { 3600 } else { 600 };
    SESSION_SECS.store(login, Ordering::Relaxed);
    let cmd: &'static str = Box::leak(format!("{cmd}\r").into_boxed_str());
    let out = boot(
        log,
        &loader,
        &[
            // The fresh disk's root must choose a new password at the first login.
            Step::Expect("login: "),
            Step::Send("root\r"),
            Step::Expect("Password: "),
            Step::Send("root\r"),
            Step::Expect("New password: "),
            Step::Send("root-pw\r"),
            Step::Expect("Retype new password: "),
            Step::Send("root-pw\r"),
            Step::Expect("/root> "),
            Step::Do(Box::leak(Box::new(move || {
                SESSION_SECS.store(login + secs + 900, Ordering::Relaxed);
                // soak prints every minute, and its crashes more often.
                QUIET_SECS.store(180, Ordering::Relaxed);
                Ok(())
            }))),
            Step::Send(cmd),
            Step::Expect(done),
            Step::Expect("> "),
        ],
    );
    QUIET_SECS.store(0, Ordering::Relaxed);
    SESSION_SECS.store(BOOT_TIMEOUT.as_secs(), Ordering::Relaxed);
    out
}

fn soak(minutes: u64) -> Result {
    WATCHDOG_PAUSE.store(true, Ordering::Relaxed);
    host_server()?;
    // The release disk on the dev VM; `vbox_session` starts it again with the console attached.
    vbox_run(true, Some("headless"), false)?;
    vbox_quiet(&["controlvm", VM, "poweroff"]);
    while vm_info("VMState").is_some_and(|s| s != "poweroff" && s != "aborted") {
        thread::sleep(Duration::from_millis(200));
    }
    SESSION_SECS.store(minutes * 60 + 600, Ordering::Relaxed);
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let gui = {
        let stop = stop.clone();
        move || -> Result {
            let stop = stop.clone();
            thread::spawn(move || {
                let mut x = Instant::now().elapsed().as_nanos() as u64 | 1;
                let mut rand = move || {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    x
                };
                while !stop.load(Ordering::Relaxed) {
                    let r = rand();
                    let (px, py) = (300 + (r % 1300) as i32, 100 + ((r >> 16) % 800) as i32);
                    let _ = vbox_mouse(px, py, 0, 0);
                    if r >> 40 & 3 == 0 {
                        let _ = vbox_mouse(px, py, 0, 1);
                        let _ = vbox_mouse(px, py, 0, 0);
                    }
                    if r >> 44 & 7 == 0 {
                        let _ = vbox(&["controlvm", VM, "keyboardputstring", "echo soak\n"]);
                    }
                    thread::sleep(Duration::from_millis(1500));
                }
            });
            Ok(())
        }
    };
    let gui: &dyn Fn() -> Result = &gui;
    let cmd = format!("soak {} 7\r", minutes * 60);
    let mut steps = vec![
        Step::Expect("login: "),
        Step::Send("root\r"),
        Step::Expect("Password: "),
        Step::Send("root\r"),
        Step::Expect("New password: "),
        Step::Send("root-pw\r"),
        Step::Expect("Retype new password: "),
        Step::Send("root-pw\r"),
        Step::Expect("/root> "),
        pause(1000),
    ];
    // A Terminal only: System Info's "end process" button, clicked at random, ended processes
    // (the login shell once), which is what that button is for.
    steps.extend(open_app(Target::Vbox, 0));
    steps.extend([
        Step::Do(gui),
        Step::Send(&cmd),
        Step::Expect("SOAK: "),
        Step::Expect("> "),
        Step::Send("svc; echo SOAK_RAM; free\r"),
        Step::Expect("SOAK_RAM"),
        Step::Expect(" KiB"),
        Step::Expect("> "),
    ]);
    let log = vbox_session("soak", None, &steps);
    stop.store(true, Ordering::Relaxed);
    SESSION_SECS.store(BOOT_TIMEOUT.as_secs(), Ordering::Relaxed);
    let log = log?;
    for l in log
        .lines()
        .filter(|l| l.starts_with("soak: "))
        .rev()
        .take(3)
    {
        println!("{}", l.trim_end());
    }
    if log.contains("SOAK: PASS") {
        println!("soak ({minutes} min): PASS");
        Ok(())
    } else {
        Err(format!("soak ({minutes} min): FAIL; see the log"))
    }
}

/// One server fuzzed alone on QEMU, as `bob`: `cargo xtask fuzz <server> [secs] [seed]
/// [trace-from]` (see `fuzz` in `apps/bench`); for chasing what `stress` found.
fn fuzz_one(server: &str, secs: u64, seed: u64, trace: Option<&str>) -> Result {
    let loader = build(Platform::Qemu, true, false)?;
    disk_image(&qemu_disk(), None)?;
    SESSION_SECS.store(secs + 120, Ordering::Relaxed);
    // the WebAssembly loader is fuzzed by /bin/wasm itself.
    let cmd = if server == "wasm" {
        format!("wasm --fuzz {secs} {seed}\r")
    } else {
        format!("fuzz {server} {secs} {seed} {}\r", trace.unwrap_or(""))
    };
    // USB pipes are root's only; every other server is fuzzed as bob.
    let (user, password, prompt) = match server {
        "usb" => ("root\r", "root-pw\r", "/root> "),
        _ => ("bob\r", "bob-pw\r", "/home/bob> "),
    };
    let result = boot(
        &format!("fuzz-{server}"),
        &loader,
        &[
            Step::Expect("login: "),
            Step::Send(user),
            Step::Expect("Password: "),
            Step::Send(user),
            Step::Expect("New password: "),
            Step::Send(password),
            Step::Expect("Retype new password: "),
            Step::Send(password),
            Step::Expect(prompt),
            Step::Send(&cmd),
            Step::Expect("FUZZ "),
            Step::Expect("> "),
        ],
    );
    SESSION_SECS.store(BOOT_TIMEOUT.as_secs(), Ordering::Relaxed);
    let out = result?;
    let line = out.lines().find(|l| l.starts_with("FUZZ ")).unwrap_or("");
    println!("{}", line.trim_end());
    if line.contains("PASS") {
        Ok(())
    } else {
        Err(format!("fuzz {server}: FAIL"))
    }
}

/// sshd under fire from the host for `secs`: random bytes, a good banner then garbage,
/// a good banner and a mangled KEXINIT; a real login every 30 s must work, and sshd must never
/// end (svcmgr would say so on the console).
fn fuzz_ssh(secs: u64) -> Result {
    let loader = build(Platform::Qemu, true, true)?;
    disk_image(&qemu_disk(), None)?;
    SESSION_SECS.store(secs + 300, Ordering::Relaxed);
    let run: &'static dyn Fn() -> Result = Box::leak(Box::new(move || {
        use std::io::{Read, Write};
        let start = Instant::now();
        let (mut seed, mut conns, mut logins) = (0x5e05_5eed_u64, 0u64, 0u64);
        let mut rand = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut last_login = Instant::now();
        while start.elapsed() < Duration::from_secs(secs) {
            if let Ok(mut s) = std::net::TcpStream::connect("127.0.0.1:2222") {
                let _ = s.set_read_timeout(Some(Duration::from_millis(200)));
                let kind = rand() % 3;
                if kind > 0 {
                    let _ = s.write_all(b"SSH-2.0-OpenSSH_9.9\r\n");
                }
                let mut junk = vec![0u8; (rand() % 4000) as usize + 1];
                for b in junk.iter_mut() {
                    *b = rand() as u8;
                }
                if kind == 2 && junk.len() > 6 {
                    // A packet header: length, padding, SSH_MSG_KEXINIT (20); the rest random.
                    let len = (junk.len() - 4) as u32;
                    junk[..4].copy_from_slice(&len.to_be_bytes());
                    junk[5] = 20;
                }
                let _ = s.write_all(&junk);
                let _ = s.read(&mut [0u8; 512]);
                conns += 1;
            }
            // About 2 a second: faster, closed connections hold net's 52 TCP buffers (TIME-WAIT)
            // and new ones are refused until they free (a limit noted in the earlier report).
            std::thread::sleep(Duration::from_millis(300));
            if last_login.elapsed() > Duration::from_secs(30) {
                // Three tries, 5 s apart: a busy moment may refuse one connection.
                let mut last = String::new();
                let ok = (0..3).any(|i| {
                    if i > 0 {
                        std::thread::sleep(Duration::from_secs(5));
                    }
                    match ssh_run(&["root@127.0.0.1", "echo fuzz-alive"], &[], None) {
                        Ok((0, out)) if out.contains("fuzz-alive") => true,
                        Ok((code, out)) => {
                            last = format!("{code}: {out:?}");
                            false
                        }
                        Err(e) => {
                            last = e;
                            false
                        }
                    }
                });
                if !ok {
                    return Err(format!("login during the fuzz failed 3 times ({last})"));
                }
                logins += 1;
                last_login = Instant::now();
            }
        }
        println!("fuzz-ssh: {conns} garbage connections, {logins} logins in {secs} s");
        Ok(())
    }));
    let result = boot(
        "fuzz-ssh",
        &loader,
        &[
            Step::Expect("login: "),
            Step::Send("root\r"),
            Step::Expect("Password: "),
            Step::Send("root\r"),
            Step::Expect("New password: "),
            Step::Send("root-pw\r"),
            Step::Expect("Retype new password: "),
            Step::Send("root-pw\r"),
            Step::Expect("/root> "),
            ssh_authorize_step(),
            Step::Expect("keys-set"),
            Step::Do(run),
            Step::Send("svc list\r"),
            Step::Expect("sshd       daemon"),
            Step::Expect("> "),
        ],
    );
    SESSION_SECS.store(BOOT_TIMEOUT.as_secs(), Ordering::Relaxed);
    let out = result?;
    if out.contains("svcmgr: sshd ended") {
        return Err("fuzz-ssh: FAIL (sshd ended during the fuzz)".into());
    }
    println!("FUZZ sshd: PASS");
    Ok(())
}

/// `qemu-img` puts a random content id (`CID=` and 8 hex digits) in the VMDK's descriptor; a
/// fixed one, from the version, makes two builds of one commit give the same OVA, byte for byte.
fn fix_vmdk_cid(vmdk: &Path) -> Result {
    let mut data = fs::read(vmdk).map_err(|e| format!("{}: {e}", vmdk.display()))?;
    let at = data
        .windows(5)
        .position(|w| w == b"\nCID=")
        .ok_or("no CID in the VMDK descriptor")?
        + 5;
    let mut id = [0u8; 4];
    fixed_bytes("vmdk cid", &mut id);
    let hex: String = id.iter().map(|b| format!("{b:02x}")).collect();
    data[at..at + 8].copy_from_slice(hex.as_bytes());
    fs::write(vmdk, data).map_err(|e| e.to_string())
}
