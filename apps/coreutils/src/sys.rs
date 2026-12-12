//! System commands: date, echo, env, false, free, kill, lspci, ps, reboot, shutdown, sleep,
//! sync, true, uptime, which (most were shell built-ins; as programs they work in
//! pipelines: `ps | grep shell`).

use alloc::vec::Vec;
use core::time::Duration;

use libos::{eprintln, print, println};

use crate::{fail, usage};

pub fn run(cmd: &str, args: &[&str]) -> i64 {
    match cmd {
        "true" => 0,
        "false" => 1,
        "echo" => {
            println!("{}", args.join(" "));
            0
        }
        "env" => {
            for (k, v) in libos::vars() {
                println!("{k}={v}");
            }
            0
        }
        "which" => {
            let mut code = 0;
            for name in args {
                match libos::which(name) {
                    Ok(path) => println!("{path}"),
                    Err(_) => {
                        eprintln!("which: {name}: not found");
                        code = 1;
                    }
                }
            }
            code
        }
        "sleep" => match args.first().and_then(|s| s.parse::<u64>().ok()) {
            Some(s) => libos::sleep(Duration::from_secs(s)).map_or(1, |()| 0),
            None => usage("sleep <seconds>"),
        },
        // the version of the running system slot (`/usr/lib/os-release` says the
        // same), the kernel and the machine.
        "uname" => {
            println!(
                "seOS {} seL4 17.0.0 aarch64",
                option_env!("SEOS_VERSION").unwrap_or("dev")
            );
            0
        }
        "uptime" => {
            let s = libos::now().as_secs();
            println!("up {}h {:02}m {:02}s", s / 3600, s / 60 % 60, s % 60);
            0
        }
        "date" => match args {
            [] => {
                let (y, mo, d, h, mi, s) = crate::civil(libos::wall_clock().unwrap_or(0));
                let source = match libos::sys::clock_source() {
                    Ok(abi::devices::clock::NTP) => "ntp",
                    Ok(abi::devices::clock::MANUAL) => "set by hand",
                    _ => "rtc",
                };
                println!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02} UTC ({source})");
                0
            }
            ["-s", secs] => match secs.parse() {
                Ok(secs) => match libos::sys::set_wall_clock(secs) {
                    Ok(()) => 0,
                    Err(e) => fail("date", "the clock", e),
                },
                Err(_) => usage("date [-s <seconds since 1970>]"),
            },
            _ => usage("date [-s <seconds since 1970>]"),
        },
        "free" => match libos::sys::meminfo() {
            Ok(m) => {
                let kib = |b: u64| b / 1024;
                println!("{:>12} {:>12} {:>12}", "total", "used", "free");
                println!(
                    "{:>9} KiB {:>9} KiB {:>9} KiB",
                    kib(m.total),
                    kib(m.total - m.free),
                    kib(m.free)
                );
                println!(
                    "programs may take {} KiB more; {} capability slots free ({} more in untyped pieces); {} heap pieces in 4 KiB pages (fragmentation)",
                    kib(m.programs_free),
                    m.slots_free,
                    m.slots_in_pieces,
                    m.small_fallbacks
                );
                0
            }
            Err(e) => fail("free", "memory", e),
        },
        "ps" => ps(),
        //.6, 38.0 (ADR-51), test builds: the "bad driver". A driver (nic0, blk or
        // usb) asks its device to reach a page of init's; dmaguard must refuse, init end the
        // driver, the page stay as it was.
        "dmatest" => {
            let (name, target) = match args {
                [] | ["nic"] => ("nic0", 0),
                ["blk"] => ("blk", 1),
                ["usb"] => ("usb", 2),
                // ADR-59: blk's request let through by dmaguard; the SMMU must stop it.
                ["smmu"] => ("blk", 3),
                _ => {
                    eprintln!("usage: dmatest [nic|blk|usb|smmu]");
                    return 2;
                }
            };
            let init = libos::Handle::from_slot(abi::CAP_INIT);
            if let Err(e) = init.control(abi::init::DMA_TEST, target) {
                return fail("dmatest", name, e);
            }
            let _ = libos::sleep(core::time::Duration::from_secs(2));
            // sysinit answers through init; 2 is "not known yet".
            let mut check = init.control(abi::init::DMA_CHECK, 0);
            for _ in 0..50 {
                if check != Ok(2) {
                    break;
                }
                let _ = libos::sleep(core::time::Duration::from_millis(100));
                check = init.control(abi::init::DMA_CHECK, 0);
            }
            if check == Ok(1) {
                println!("dmatest: PASS (the page outside {name}'s zone is unchanged)");
                0
            } else {
                eprintln!("dmatest: FAIL (the page outside {name}'s zone changed)");
                1
            }
        }
        // ADR-60, test builds: init hangs for good; the watchdog must reset the
        // machine (within a minute of svcmgr's last feed).
        "wdtest" => {
            // Fed once at least: the running limits apply, not the boot's (on an SD card
            // `svcmgr` starts after the login prompt).
            for _ in 0..300 {
                if libos::sys::watchdog_fed() == Ok(true) {
                    break;
                }
                let _ = libos::sleep(core::time::Duration::from_secs(1));
            }
            // ADR-61: `hw`, the software watchdog stopped first: QEMU's hardware one.
            if args == ["hw"] {
                if let Err(e) = libos::sys::stop_software_watchdog() {
                    return fail("wdtest", "software watchdog", e);
                }
                println!("wdtest: software watchdog stopped");
            }
            println!("wdtest: init hangs now; the watchdog must reset the machine");
            let init = libos::Handle::from_slot(abi::CAP_INIT);
            let r = init.control(abi::init::HANG, 0);
            eprintln!("wdtest: init answered ({r:?}): not a test build");
            1
        }
        "kill" => match args {
            [arg] => {
                // A PID, or a program's name: every process of that name.
                let pids: alloc::vec::Vec<u64> = match arg.parse() {
                    Ok(pid) => alloc::vec![pid],
                    Err(_) => {
                        let mut procs = [abi::ProcInfo::default(); 64];
                        let n = libos::sys::ps(&mut procs).unwrap_or(0);
                        procs[..n]
                            .iter()
                            .filter(|p| {
                                let len = p.name.iter().position(|&b| b == 0).unwrap_or(16);
                                &p.name[..len] == arg.as_bytes()
                            })
                            .map(|p| p.pid)
                            .collect()
                    }
                };
                if pids.is_empty() {
                    eprintln!("kill: no such process: {arg}");
                    return 1;
                }
                let mut code = 0;
                for pid in pids {
                    if libos::sys::kill(pid).is_err() {
                        eprintln!("kill: no such process: {pid}");
                        code = 1;
                    }
                }
                code
            }
            _ => usage("kill <pid>|<name>"),
        },
        "sync" => libos::fs::sync().map_or_else(|e| fail("sync", "/", e), |()| 0),
        "shutdown" => {
            println!("Powering off.");
            eprintln!("shutdown failed: {:?}", libos::sys::shutdown());
            1
        }
        "reboot" => {
            println!("Restarting.");
            eprintln!("reboot failed: {:?}", libos::sys::reboot());
            1
        }
        "lspci" => lspci(),
        "svc" => svc(args),
        _ => 127,
    }
}

fn ps() -> i64 {
    let mut procs = [abi::ProcInfo::default(); 64];
    let Ok(n) = libos::sys::ps(&mut procs) else {
        eprintln!("ps: failed");
        return 1;
    };
    println!("{:>6}  {:<8} {:>8}  NAME", "PID", "STATE", "MEM");
    for p in &procs[..n] {
        let state = match p.state {
            abi::state::WAITING => "waiting",
            abi::state::SERVER => "server",
            _ => "running",
        };
        let len = p.name.iter().position(|&b| b == 0).unwrap_or(16);
        let name = core::str::from_utf8(&p.name[..len]).unwrap_or("?");
        println!("{:>6}  {state:<8} {:>5} KiB  {name}", p.pid, p.ram / 1024);
    }
    0
}

/// the daemons of `/etc/services` (`svcmgr`'s), each with its process if it runs.
fn daemons() {
    let text = libos::fs::read_to_string("/etc/services").unwrap_or_default();
    let mut procs = [abi::ProcInfo::default(); 64];
    let n = libos::sys::ps(&mut procs).unwrap_or(0);
    let mut name: Option<&str> = None;
    for line in text
        .lines()
        .map(|l| l.split('#').next().unwrap_or("").trim())
    {
        if let Some(block) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            name = block.strip_prefix("daemon ").map(str::trim);
            continue;
        }
        let (Some(d), Some(("binary", bin))) = (
            name,
            line.split_once('=').map(|(k, v)| (k.trim(), v.trim())),
        ) else {
            continue;
        };
        let base = bin.rsplit('/').next().unwrap_or(bin).as_bytes();
        let running = procs[..n].iter().find(|p| {
            let len = p.name.iter().position(|&b| b == 0).unwrap_or(16);
            &p.name[..len] == base
        });
        match running {
            Some(p) => println!(
                "{d:<10} {:<10} {:>6} {:>8} {:>6} KiB",
                "daemon",
                p.pid,
                "-",
                p.ram / 1024
            ),
            None => println!(
                "{d:<10} {:<10} {:>6} {:>8} {:>10}",
                "stopped", "-", "-", "-"
            ),
        }
    }
}

/// `svc list`, `svc restart <name>`.
fn svc(args: &[&str]) -> i64 {
    let mut list = [abi::ServiceInfo::default(); 16];
    let n = match libos::sys::services(&mut list) {
        Ok(n) => n,
        Err(e) => return fail("svc", "services", e),
    };
    fn name(s: &abi::ServiceInfo) -> &str {
        let len = s.name.iter().position(|&b| b == 0).unwrap_or(16);
        core::str::from_utf8(&s.name[..len]).unwrap_or("?")
    }
    match args {
        ["list"] | [] => {
            println!(
                "{:<10} {:<10} {:>6} {:>8} {:>10}",
                "SERVICE", "STATE", "PID", "RESTARTS", "MEMORY"
            );
            for s in &list[..n] {
                let state = match s.state {
                    0 => "running",
                    1 => "restarting",
                    2 => "stopped",
                    _ => "-",
                };
                println!(
                    "{:<10} {state:<10} {:>6} {:>8} {:>6} KiB",
                    name(s),
                    s.pid,
                    s.restarts,
                    s.memory_kib
                );
            }
            daemons();
            0
        }
        ["restart", which] => match list[..n].iter().position(|s| name(s) == *which) {
            // Restarting fs drops its cache: write it back first.
            Some(i) => match libos::fs::sync().and_then(|()| libos::sys::restart_service(i)) {
                Ok(()) => {
                    println!("{which} restarted");
                    0
                }
                Err(libos::Error::NotPermitted) => {
                    eprintln!("svc: permission denied (root only)");
                    1
                }
                Err(e) => fail("svc", which, e),
            },
            None => {
                eprintln!("svc: no such service: {which}");
                1
            }
        },
        _ => usage("svc list | svc restart <name>"),
    }
}

fn lspci() -> i64 {
    let mut list = [abi::PciInfo::default(); 32];
    let n = match libos::sys::pci_devices(&mut list) {
        Ok(n) => n,
        Err(e) => return fail("lspci", "devices", e),
    };
    for d in &list[..n] {
        let kind = match d.class >> 8 {
            0x0108 => "NVMe",
            0x0805 => "SD host",
            0x0200 => "Ethernet",
            0x0300 => "display",
            0x0600 => "host bridge",
            0x0604 => "PCI bridge",
            0x0c03 => "USB",
            _ => "",
        };
        let mut line = alloc::format!(
            "00:{:02x}.{}  {:04x}:{:04x}  class {:06x}  {kind:<12}",
            d.bdf >> 3,
            d.bdf & 7,
            d.vendor,
            d.device,
            d.class
        );
        if d.irq != 0 {
            line.push_str(&alloc::format!("  irq {}", d.irq));
        }
        let bars: Vec<alloc::string::String> = d
            .bar
            .iter()
            .zip(&d.bar_len)
            .enumerate()
            .filter(|(_, (_, len))| **len != 0)
            .map(|(k, (addr, len))| alloc::format!("  bar{k} {addr:#x}+{}K", len / 1024))
            .collect();
        print!("{line}{}\n", bars.concat());
    }
    // ADR-51: how devices' DMA is confined. ADR-59: where the
    // machine has an SMMU (QEMU's `iommu=smmuv3`) it confines them too; the boot log says so.
    println!("DMA: confined by dmaguard, and by the SMMU where the boot log says \"SMMU on\"");
    0
}
