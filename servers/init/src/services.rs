//! The service manager, part of `init` (ADR-3): which system services exist, their
//! restart policy and memory budget (`services.conf`, built in; `/etc/services` may change the
//! policy later), and crash bookkeeping: a crashed service starts again after a growing delay;
//! 5 crashes within a minute stop it.

use alloc::string::String;
use alloc::vec::Vec;

const CONFIG: &str = include_str!("../services.conf");
/// Crashes within `WINDOW_S` seconds that stop a service.
const MAX_CRASHES: usize = 5;
const WINDOW_S: u64 = 60;
/// Delay before a restart, by the number of recent crashes (1st crash: at once).
const BACKOFF_MS: [u64; MAX_CRASHES] = [0, 100, 400, 1600, 3200];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Which {
    Ui,
    Devices,
    Fs,
    Net,
    Login,
    /// Card `i`'s driver (ADR-35); `[nic]` in the configuration sets them all.
    Nic(u8),
}

/// The caps `init`'s code gives each service; the configuration must say the same.
fn caps_of(which: Which) -> &'static [&'static str] {
    match which {
        Which::Ui => &[
            "console-uart",
            "uart-irq",
            "log-page",
            "devices",
            "xhci",
            "usb-irq",
            "dma",
            "fw-cfg",
            "framebuffer",
        ],
        Which::Devices => &[
            "console",
            "rtc",
            "gpio",
            "gpio-irq",
            "irq-control",
            "smc",
            "pci-config",
            "init-alarm",
            // a virtio-rng, when the machine has one.
            "pci-device",
            "dma",
        ],
        Which::Fs => &[
            "console",
            "devices",
            "pci-device",
            "pci-irq",
            "dma",
            "fs-page",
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
        ],
        Which::Login => &["console", "devices", "fs", "net", "set-user"],
    }
}

pub struct Service {
    pub name: &'static str,
    pub which: Which,
    pub restart: bool,
    pub memory_kib: u32,
    /// Its process index while it runs.
    pub index: Option<usize>,
    /// Counter ticks of its recent crashes.
    crashes: Vec<u64>,
    pub restarts: u32,
    /// Asked to start again, waiting for its image (`net`).
    pub restarts_pending: bool,
    pub stopped: bool,
    /// Counter tick at which it should start again.
    pub due: Option<u64>,
    /// It has something to run on: a `nic` only for a card that was found (`svc list` shows
    /// only these).
    pub present: bool,
}

pub fn table() -> Vec<Service> {
    let mut list: Vec<Service> = [
        ("ui", Which::Ui),
        ("devices", Which::Devices),
        ("fs", Which::Fs),
        ("net", Which::Net),
        ("login", Which::Login),
        ("nic0", Which::Nic(0)),
        ("nic1", Which::Nic(1)),
        ("nic2", Which::Nic(2)),
        ("nic3", Which::Nic(3)),
    ]
    .into_iter()
    .map(|(name, which)| Service {
        name,
        which,
        restart: true,
        memory_kib: 2048,
        index: None,
        crashes: Vec::new(),
        restarts: 0,
        restarts_pending: false,
        stopped: false,
        due: None,
        present: !matches!(which, Which::Nic(_)),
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
            // `[daemon <name>]`: `svcd`'s, not a system service; skipped here.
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
                "restart" => {
                    list[i].restart = match value {
                        "always" => true,
                        "never" => false,
                        _ => return Err(err("restart is always or never")),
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
                "binary" | "after" | "caps" if !built_in => {
                    return Err(err("only restart and memory can change at run time"));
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

/// What to do after a crash at counter tick `now` (`hz` ticks a second): `Some(delay ticks)` to
/// start it again, `None` if it must stay stopped.
pub fn crashed(s: &mut Service, now: u64, hz: u64) -> Option<u64> {
    if !s.restart {
        s.stopped = true;
        return None;
    }
    s.crashes.retain(|&t| now.saturating_sub(t) < WINDOW_S * hz);
    s.crashes.push(now);
    if s.crashes.len() >= MAX_CRASHES {
        s.stopped = true;
        return None;
    }
    Some(BACKOFF_MS[s.crashes.len() - 1] * hz / 1000)
}

/// Self-check of the policy and the parser (test builds, before the servers start).
#[cfg(feature = "selftest")]
pub fn check() {
    let mut list = table();
    assert_eq!(
        list[2].memory_kib, 8192,
        "built-in services.conf not applied"
    );
    let fs = &mut list[2];
    let hz = 1000;
    let delays: Vec<Option<u64>> = (0..5).map(|i| crashed(fs, 10_000 + i, hz)).collect();
    assert_eq!(delays, [Some(0), Some(100), Some(400), Some(1600), None]);
    assert!(fs.stopped);
    // Crashes more than a minute apart never stop it.
    let login = &mut list[4];
    assert!((0..10).all(|i| crashed(login, i * 61_000, hz) == Some(0)));
    assert!(apply(&mut list, "[fs]\nmemory = 4096\nrestart = never\n", false).is_ok());
    assert!(list[2].memory_kib == 4096 && !list[2].restart);
    assert!(apply(&mut list, "[fs]\ncaps = console\n", false).is_err());
    assert!(apply(&mut list, "[nope]\nrestart = always\n", false).is_err());
    // Daemons' blocks are svcd's: skipped, and the system services' after them still apply.
    assert!(
        apply(
            &mut list,
            "[daemon httpd]\nbinary = /bin/httpd\nargs = --tls\n[fs]\nmemory = 5120\n",
            false
        )
        .is_ok()
    );
    assert!(list[2].memory_kib == 5120);
    assert!(apply(&mut list, "memory = 1024\n", false).is_err());
    assert!(apply(&mut list, "[ui]\nmemory = 1\n", false).is_err());
    log::info!("services: policy self-check passed");
}
