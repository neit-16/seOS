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
const VERSION: &str = "0.7.0";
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
mod boot;
mod budget;
mod build;
mod disk;
mod fuzzeng;
mod host;
mod long;
mod qemu;
mod release;
mod spec;
mod steps;
mod vbox;
mod wasi;
mod workloads;

use boot::*;
use budget::*;
use build::*;
use disk::*;
use host::*;
use long::*;
use qemu::*;
use release::*;
use steps::*;
use vbox::*;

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
