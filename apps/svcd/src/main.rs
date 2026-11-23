//! `svcd`: starts the daemons of `/etc/services` and starts them again when they end.
//! `login` starts it once at boot, as root. Daemons are ordinary programs, not system services:
//! `init` knows nothing of them (ADR-32).
//!
//! ```text
//! [daemon httpd]
//! binary = /bin/httpd
//! args = --tls 8443
//! user = root            # a name from /etc/names; root by default
//! restart = always       # or never
//! ```
//!
//! A daemon's output goes to `/var/log/<name>.log`. One that ends is started again after
//! 0, 0.1, 0.4, 1.6, 3.2 s for its crashes in the last minute; the fifth stops it (as `init`
//! does for system services).
#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::time::Duration;

use libos::{Command, Stdio};
use libos::{eprintln, fs, println};

libos::entry!(main);

const BACKOFF_MS: [u64; 5] = [0, 100, 400, 1600, 3200];
const WINDOW: Duration = Duration::from_secs(60);

struct Daemon {
    name: String,
    binary: String,
    args: Vec<String>,
    user: String,
    restart: bool,
    pid: Option<libos::Pid>,
    /// Its log, kept open while it runs (the child takes over a shared handle).
    log: Option<fs::File>,
    crashes: Vec<Duration>,
}

/// `[daemon name]` blocks; other blocks (system services, for `init`) are skipped.
fn parse(text: &str) -> Vec<Daemon> {
    let mut list: Vec<Daemon> = Vec::new();
    let mut inside = false;
    for (n, raw) in text.lines().enumerate() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Some(block) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            inside = false;
            if let Some(name) = block.strip_prefix("daemon ") {
                inside = true;
                list.push(Daemon {
                    name: name.trim().into(),
                    binary: String::new(),
                    args: Vec::new(),
                    user: "root".into(),
                    restart: true,
                    pid: None,
                    log: None,
                    crashes: Vec::new(),
                });
            }
            continue;
        }
        let Some(d) = list.last_mut().filter(|_| inside) else {
            continue;
        };
        let Some((key, value)) = line.split_once('=') else {
            eprintln!("svcd: /etc/services line {}: expected key = value", n + 1);
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "binary" => d.binary = value.into(),
            "args" => d.args = value.split_whitespace().map(String::from).collect(),
            "user" => d.user = value.into(),
            "restart" => d.restart = value != "never",
            k => eprintln!("svcd: /etc/services line {}: unknown key {k}", n + 1),
        }
    }
    list.retain(|d| {
        if d.binary.is_empty() {
            eprintln!("svcd: daemon {}: no binary; skipped", d.name);
        }
        !d.binary.is_empty()
    });
    list
}

/// The user's uid and gid from `/etc/names` (`name:uid:gid:home`).
fn ids_of(user: &str) -> Option<(u32, u32)> {
    let names = fs::read_to_string("/etc/names").ok()?;
    names.lines().find_map(|l| {
        let mut f = l.split(':');
        (f.next()? == user).then_some(())?;
        Some((f.next()?.parse().ok()?, f.next()?.parse().ok()?))
    })
}

fn start(d: &mut Daemon) {
    let Some((uid, gid)) = ids_of(&d.user) else {
        eprintln!("svcd: {}: no user {}", d.name, d.user);
        return;
    };
    let path = format!("/var/log/{}.log", d.name);
    let log = match fs::File::append(&path) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("svcd: {path}: {e:?}");
            return;
        }
    };
    let out = Stdio::Handle(log.handle());
    match Command::new(&d.binary)
        .args(&d.args)
        .daemon()
        .user(uid, gid)
        .cwd("/")
        .focus(false)
        .stdout(out)
        .stderr(out)
        .spawn()
    {
        Ok(pid) => {
            println!("svcd: started {} (pid {pid}, user {})", d.name, d.user);
            d.pid = Some(pid);
            d.log = Some(log);
        }
        Err(e) => eprintln!("svcd: cannot start {}: {e:?}", d.name),
    }
}

fn main(_args: libos::Args) -> i64 {
    if libos::ids().uid != 0 {
        eprintln!("svcd: runs as root (login starts it at boot)");
        return 1;
    }
    let mut daemons = parse(&fs::read_to_string("/etc/services").unwrap_or_default());
    for d in daemons.iter_mut() {
        start(d);
    }
    loop {
        let Ok(pid) = libos::wait_any() else {
            // No daemon left running.
            return 0;
        };
        let code = match libos::wait(pid) {
            Ok(abi::init::KILLED) => String::from("killed"),
            Ok(c) => format!("exit code {c}"),
            Err(_) => String::from("an unknown status"),
        };
        let Some(d) = daemons.iter_mut().find(|d| d.pid == Some(pid)) else {
            continue;
        };
        d.pid = None;
        d.log = None;
        if !d.restart {
            println!(
                "svcd: {} ended ({code}); not restarted (restart = never)",
                d.name
            );
            continue;
        }
        let now = libos::now();
        d.crashes.retain(|&t| now - t < WINDOW);
        d.crashes.push(now);
        let Some(&ms) = BACKOFF_MS
            .get(d.crashes.len() - 1)
            .filter(|_| d.crashes.len() < 5)
        else {
            println!("svcd: {} ended 5 times in a minute; stopped", d.name);
            continue;
        };
        println!(
            "svcd: {} ended ({code}); starting it again in {ms} ms",
            d.name
        );
        if ms > 0 {
            let _ = libos::sleep(Duration::from_millis(ms));
        }
        start(d);
    }
}
