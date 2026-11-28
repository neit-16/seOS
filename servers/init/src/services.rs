//! The system services `init` starts: which exist, in which order, with which caps
//! and memory budget (`services.conf`, built in; `/etc/services` may change `memory` later).
//! ADR-46: the restart policy (backoff, 5 crashes in a minute) is `svcmgr`'s; `init`
//! starts a service again when `svcmgr` asks (`SVC_SET`), and `svcmgr` itself after a second.

use alloc::string::String;
use alloc::vec::Vec;

const CONFIG: &str = include_str!("../services.conf");

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Which {
    Ui,
    Devices,
    Fs,
    Net,
    Login,
    /// Card `i`'s driver (ADR-35); `[nic]` in the configuration sets them all.
    Nic(u8),
    /// ADR-46: the service manager, `/sbin/svcmgr`.
    Svcmgr,
    /// ADR-48: the disk's driver.
    Blk,
    /// ADR-49: the USB host.
    Usb,
    /// ADR-51: the DMA guard.
    Dmaguard,
}

/// The caps `init`'s code gives each service; the configuration must say the same.
fn caps_of(which: Which) -> &'static [&'static str] {
    match which {
        Which::Ui => &[
            "console-uart",
            "uart-irq",
            "log-page",
            "devices",
            // ADR-49: input from `usb`.
            "hid-page",
            "fw-cfg",
            "framebuffer",
        ],
        Which::Devices => &[
            "console",
            "rtc",
            "gpio",
            "gpio-irq",
            // ADR-47: its timer thread, and SchedControl to arm it.
            "timer",
            "smc",
            "pci-config",
            "init-alarm",
            // a virtio-rng, when the machine has one.
            "pci-device",
            "dma",
            // ADR-51: which goes through dmaguard.
            "dmaguard",
        ],
        // ADR-48: the disk through `blk`, in the region they share.
        Which::Fs => &["console", "devices", "fs-page", "disk"],
        // ADR-51: `dmaguard` for every driver.
        Which::Blk => &[
            "console",
            "devices",
            "pci-device",
            "pci-irq",
            "disk",
            "dmaguard",
        ],
        Which::Usb => &[
            "console",
            "devices",
            "pci-device",
            "pci-irq",
            "dma",
            "hid-page",
            "dmaguard",
        ],
        Which::Net => &["console", "devices", "net-page", "nic-ports"],
        Which::Nic(_) => &[
            "console",
            "devices",
            "pci-device",
            "pci-irq",
            "dma",
            "nic-region",
            // a virtio-mmio card's registers and interrupt instead of PCI's.
            "virtio-mmio",
            // ADR-51: the card goes through dmaguard.
            "dmaguard",
        ],
        // ADR-51: init's window table (read-only), its reports page, a signal to init.
        Which::Dmaguard => &["guard-table", "guard-reports", "init-signal"],
        Which::Login | Which::Svcmgr => &["console", "devices", "fs", "net", "set-user"],
    }
}

pub struct Service {
    pub name: &'static str,
    pub which: Which,
    pub memory_kib: u32,
    /// ADR-47: its CPU budget, µs every period µs (`cpu = budget/period`); `None`:
    /// no limit, a 10 ms round-robin slice. Kernel-started services only (`ui`, `devices`,
    /// `fs`, `net`, `nic`).
    pub cpu: Option<(u32, u32)>,
    /// Its process index while it runs.
    pub index: Option<usize>,
    pub restarts: u32,
    /// Asked to start again, waiting for its image (`net`).
    pub restarts_pending: bool,
    /// What `svcmgr` said of it while it is down (`SVC_SET`), for `svc list`: stopped for good,
    /// or starting again after a delay.
    pub stopped: bool,
    pub restarting: bool,
    /// It has something to run on: a `nic` only for a card that was found (`svc list` shows
    /// only these).
    pub present: bool,
}

pub fn table() -> Vec<Service> {
    let mut list: Vec<Service> = [
        ("dmaguard", Which::Dmaguard),
        ("ui", Which::Ui),
        ("devices", Which::Devices),
        ("blk", Which::Blk),
        ("usb", Which::Usb),
        ("fs", Which::Fs),
        ("net", Which::Net),
        ("login", Which::Login),
        // `svc list` leaves out cards not found (and `usb` without a controller); its positions
        // are what `SVC_RESTART` and `SVC_SET` take (`service_at`).
        ("svcmgr", Which::Svcmgr),
        ("nic0", Which::Nic(0)),
        ("nic1", Which::Nic(1)),
        ("nic2", Which::Nic(2)),
        ("nic3", Which::Nic(3)),
    ]
    .into_iter()
    .map(|(name, which)| Service {
        name,
        which,
        memory_kib: 2048,
        cpu: None,
        index: None,
        restarts: 0,
        restarts_pending: false,
        stopped: false,
        restarting: false,
        present: !matches!(which, Which::Nic(_) | Which::Usb),
    })
    .collect();
    if let Err(e) = apply(&mut list, CONFIG, true) {
        log::error!("built-in services.conf: {e}");
    }
    list
}

/// Reads `[name]` blocks of `key = value` lines into the table. The built-in file also sets
/// `after` and `caps`, which are checked against `init`'s code; `/etc/services` may only change
/// `restart` and `memory`.
pub fn apply(list: &mut [Service], text: &str, built_in: bool) -> Result<(), String> {
    // The services a block sets: one, or every `nic` for `[nic]`.
    let mut current: Vec<usize> = Vec::new();
    let mut daemon = false;
    for (n, raw) in text.lines().enumerate() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let err = |what: &str| alloc::format!("line {}: {what}", n + 1);
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            // `[daemon <name>]`: `svcmgr`'s, not a system service; skipped here.
            if name.starts_with("daemon ") && !built_in {
                current.clear();
                daemon = true;
                continue;
            }
            daemon = false;
            current = (0..list.len())
                .filter(|&i| {
                    list[i].name == name
                        || (name == "nic" && matches!(list[i].which, Which::Nic(_)))
                })
                .collect();
            if current.is_empty() {
                return Err(err("unknown service"));
            }
            continue;
        }
        if daemon {
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| err("expected key = value"))?;
        let (key, value) = (key.trim(), value.trim());
        if current.is_empty() {
            return Err(err("a key before any [service]"));
        }
        for &i in &current {
            match key {
                // `svcmgr`'s policy: checked here, applied there.
                "restart" => {
                    if !matches!(value, "always" | "never") {
                        return Err(err("restart is always or never"));
                    }
                }
                "memory" => {
                    let kib: u32 = value
                        .parse()
                        .map_err(|_| err("memory is a number of KiB"))?;
                    if !(512..=65536).contains(&kib) {
                        return Err(err("memory must be 512..65536 KiB"));
                    }
                    list[i].memory_kib = kib;
                }
                "cpu" => {
                    let (b, p) = value
                        .split_once('/')
                        .and_then(|(b, p)| Some((b.trim().parse().ok()?, p.trim().parse().ok()?)))
                        .ok_or_else(|| err("cpu is budget/period, in µs"))?;
                    if !(500..=1_000_000).contains(&p) || !(500..=p).contains(&b) {
                        return Err(err("cpu: 500 µs <= budget <= period <= 1 s"));
                    }
                    list[i].cpu = Some((b, p));
                }
                "binary" | "after" | "caps" if !built_in => {
                    return Err(err("only restart, memory and cpu can change at run time"));
                }
                "binary" => {}
                "after" => {
                    // Services start in table order: a dependency must come before.
                    for dep in value.split(',').map(str::trim).filter(|d| !d.is_empty()) {
                        let d = list
                            .iter()
                            .position(|s| s.name == dep)
                            .ok_or_else(|| err("unknown dependency"))?;
                        if d >= i {
                            return Err(err("a dependency must be listed earlier"));
                        }
                    }
                }
                "caps" => {
                    let mut asked: Vec<&str> = value
                        .split(',')
                        .map(str::trim)
                        .filter(|c| !c.is_empty())
                        .collect();
                    let mut given: Vec<&str> = caps_of(list[i].which).to_vec();
                    asked.sort_unstable();
                    given.sort_unstable();
                    if asked != given {
                        return Err(err("caps differ from what init gives this service"));
                    }
                }
                _ => return Err(err("unknown key")),
            }
        }
    }
    Ok(())
}

/// Self-check of the parser (test builds, before the servers start). The restart policy's
/// tests are `svcmgr`'s.
#[cfg(feature = "selftest")]
pub fn check() {
    let mut list = table();
    let fs = list.iter().position(|s| s.which == Which::Fs).unwrap();
    assert_eq!(
        list[fs].memory_kib, 8192,
        "built-in services.conf not applied"
    );
    assert!(apply(&mut list, "[fs]\nmemory = 4096\nrestart = never\n", false).is_ok());
    assert!(list[fs].memory_kib == 4096);
    assert!(apply(&mut list, "[fs]\nrestart = sometimes\n", false).is_err());
    assert!(apply(&mut list, "[fs]\ncaps = console\n", false).is_err());
    assert!(apply(&mut list, "[nope]\nrestart = always\n", false).is_err());
    // Daemons' blocks are svcmgr's: skipped, and the system services' after them still apply.
    assert!(
        apply(
            &mut list,
            "[daemon httpd]\nbinary = /bin/httpd\nargs = --tls\n[fs]\nmemory = 5120\n",
            false
        )
        .is_ok()
    );
    assert!(list[fs].memory_kib == 5120);
    assert!(apply(&mut list, "memory = 1024\n", false).is_err());
    assert!(apply(&mut list, "[ui]\nmemory = 1\n", false).is_err());
    assert!(apply(&mut list, "[ui]\ncpu = 600/2000\n", false).is_ok());
    let ui = list.iter().position(|s| s.which == Which::Ui).unwrap();
    assert!(list[ui].cpu == Some((600, 2000)));
    assert!(apply(&mut list, "[ui]\ncpu = 3000/2000\n", false).is_err());
    assert!(apply(&mut list, "[ui]\ncpu = 30%\n", false).is_err());
    log::info!("services: policy self-check passed");
}
