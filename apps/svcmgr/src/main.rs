//! `svcmgr` (ADR-46): the service manager. `init` starts it from `/sbin/svcmgr` once
//! `fs` is up, as root, and again a second after it ends; it holds the policy that `init` (the
//! root task, mechanism only) no longer does:
//! - **System services** (`svc list`): `init` starts them with their caps and makes `svcmgr`
//!   their parent, so its `WAIT` learns when one ends. It is then started again at once, after a
//!   backoff, or never (`restart = never` in `/etc/services`, or 5 crashes in a minute), through
//!   `init` (`SVC_SET`). `login` ending without being killed is a logout, not a crash.
//! - **Daemons** (`svcd` before): the `[daemon name]` blocks of `/etc/services`:
//!
//! ```text
//! [daemon httpd]
//! binary = /bin/httpd
//! args = --tls 8443
//! user = root            # a name from /etc/names; root by default
//! restart = always       # or never
//! ```
//!
//! A daemon's output goes to `/var/log/<name>.log`. A crash is followed by a start again after
//! 0, 0.1, 0.4, 1.6, 3.2 s for its crashes in the last minute; the fifth stops it.
//!
//! ADR-64: after an update the running slot is on trial. A minute after `svcmgr`
//! starts with no crash in the last minute, it confirms the slot (the slots' state); not
//! confirmed 5 minutes after boot, the machine restarts, and the chooser counts the try.
//!
//! A new `svcmgr` takes over what the last one left: `init` makes it the parent of the services
//! and of the daemons still running, which it finds in `STATE`; services that ended meanwhile
//! are started again.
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
/// how often the watchdog is fed (its timeout is a minute).
const FEED: Duration = Duration::from_secs(5);
/// ADR-64: a slot on trial is confirmed after `svcmgr` ran this long, with no crash
/// in the last minute; not confirmed by `TRIAL_LIMIT` (since boot), the machine restarts.
const CONFIRM: Duration = Duration::from_secs(60);
const TRIAL_LIMIT: Duration = Duration::from_secs(300);
/// The daemons running, for the next `svcmgr` if this one ends (`/tmp`: gone at a reboot).
const STATE: &str = "/tmp/svcmgr.state";

/// A crash's consequence: start again after `Some(ms)`, or stop (`None`): the backoff for the
/// crashes in the last minute, at `now`; the fifth stops it.
fn crashed(crashes: &mut Vec<Duration>, now: Duration) -> Option<u64> {
    crashes.retain(|&t| now.saturating_sub(t) < WINDOW);
    crashes.push(now);
    BACKOFF_MS
        .get(crashes.len() - 1)
        .copied()
        .filter(|_| crashes.len() < BACKOFF_MS.len())
}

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

/// A system service, as `init` lists it: its position (`SVC_SET`'s index), its process.
struct System {
    name: String,
    index: usize,
    pid: Option<libos::Pid>,
    /// `abi::ServiceInfo::state`: 3 is down (it ended, and nothing starts it).
    state: u8,
    restart: bool,
    crashes: Vec<Duration>,
}

/// `[daemon name]` blocks, and the system services' `restart` (`[name]` blocks).
fn parse(text: &str) -> (Vec<Daemon>, Vec<(String, bool)>) {
    let mut list: Vec<Daemon> = Vec::new();
    let mut policy: Vec<(String, bool)> = Vec::new();
    let mut block: Option<String> = None;
    let mut inside = false;
    for (n, raw) in text.lines().enumerate() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            inside = false;
            block = None;
            if let Some(name) = name.strip_prefix("daemon ") {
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
            } else {
                block = Some(name.trim().into());
            }
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            eprintln!("svcmgr: /etc/services line {}: expected key = value", n + 1);
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        if let Some(name) = &block {
            // A system service's other keys (`memory`) are init's.
            if key == "restart" {
                let names: Vec<String> = if name == "nic" {
                    (0..4).map(|i| format!("nic{i}")).collect()
                } else {
                    alloc::vec![name.clone()]
                };
                for n in names {
                    policy.push((n, value != "never"));
                }
            }
            continue;
        }
        let Some(d) = list.last_mut().filter(|_| inside) else {
            continue;
        };
        match key {
            "binary" => d.binary = value.into(),
            "args" => d.args = value.split_whitespace().map(String::from).collect(),
            "user" => d.user = value.into(),
            "restart" => d.restart = value != "never",
            k => eprintln!("svcmgr: /etc/services line {}: unknown key {k}", n + 1),
        }
    }
    list.retain(|d| {
        if d.binary.is_empty() {
            eprintln!("svcmgr: daemon {}: no binary; skipped", d.name);
        }
        !d.binary.is_empty()
    });
    (list, policy)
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

/// Starts `d`; `announce` says so once `STATE` has its pid (`save`): a `svcmgr` killed after
/// the line is printed takes the new pid over, not a stale one. Killed between the
/// spawn and `save`, the next one adopts the daemon (`adopt`).
fn start(d: &mut Daemon) -> bool {
    let Some((uid, gid)) = ids_of(&d.user) else {
        eprintln!("svcmgr: {}: no user {}", d.name, d.user);
        return false;
    };
    let path = format!("/var/log/{}.log", d.name);
    let log = match fs::File::append(&path) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("svcmgr: {path}: {e:?}");
            return false;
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
            d.pid = Some(pid);
            d.log = Some(log);
            true
        }
        Err(e) => {
            eprintln!("svcmgr: cannot start {}: {e:?}", d.name);
            false
        }
    }
}

fn announce(d: &Daemon) {
    if let Some(pid) = d.pid {
        println!("svcmgr: started {} (pid {pid}, user {})", d.name, d.user);
    }
}

/// The system services `init` lists, with the policy of `/etc/services`.
fn systems(policy: &[(String, bool)]) -> Vec<System> {
    let mut out = [abi::ServiceInfo::default(); 16];
    let n = libos::sys::services(&mut out).unwrap_or(0);
    out[..n]
        .iter()
        .enumerate()
        .map(|(index, s)| {
            let len = s.name.iter().position(|&b| b == 0).unwrap_or(16);
            let name = String::from(core::str::from_utf8(&s.name[..len]).unwrap_or("?"));
            let restart = policy
                .iter()
                .rev()
                .find(|(n, _)| *n == name)
                .is_none_or(|(_, r)| *r);
            System {
                name,
                index,
                pid: (s.state == 0 && s.pid != 0).then_some(s.pid),
                state: s.state,
                restart,
                crashes: Vec::new(),
            }
        })
        .collect()
}

/// The processes running now: pid and name.
fn running() -> Vec<(libos::Pid, String)> {
    procs()
        .into_iter()
        .map(|(pid, name, _)| (pid, name))
        .collect()
}

/// Every process: pid, program, parent's pid.
fn procs() -> Vec<(libos::Pid, String, libos::Pid)> {
    let mut procs = [abi::ProcInfo::default(); 64];
    let n = libos::sys::ps(&mut procs).unwrap_or(0);
    procs[..n]
        .iter()
        .map(|p| {
            let len = p.name.iter().position(|&b| b == 0).unwrap_or(16);
            let name = String::from(core::str::from_utf8(&p.name[..len]).unwrap_or(""));
            (p.pid, name, p.parent)
        })
        .collect()
}

/// daemons the last `svcmgr` started but had not saved yet (it died in between):
/// `init` made them this one's children; each running a daemon's program is that daemon.
fn adopt(daemons: &mut [Daemon]) {
    let me = libos::getpid();
    let mut mine: Vec<(libos::Pid, String)> = procs()
        .into_iter()
        .filter(|p| p.2 == me)
        .map(|p| (p.0, p.1))
        .collect();
    // Pids already known (`STATE`) are not adopted twice.
    mine.retain(|(pid, _)| !daemons.iter().any(|d| d.pid == Some(*pid)));
    for d in daemons.iter_mut().filter(|d| d.pid.is_none()) {
        let program = d.binary.rsplit('/').next().unwrap_or(&d.binary);
        if let Some(k) = mine.iter().position(|(_, n)| n == program) {
            let (pid, _) = mine.remove(k);
            println!("svcmgr: took over {} (pid {pid}, not saved)", d.name);
            d.pid = Some(pid);
        }
    }
}

/// `STATE`: one `name pid` line per daemon running.
fn save(daemons: &[Daemon]) {
    let text: String = daemons
        .iter()
        .filter_map(|d| Some(format!("{} {}\n", d.name, d.pid?)))
        .collect();
    if let Err(e) = fs::write(STATE, text.as_bytes()) {
        eprintln!("svcmgr: {STATE}: {e:?}");
    }
}

/// What the last `svcmgr` left: its daemons still running (`STATE`, checked against `ps`: the
/// pid runs the daemon's program). `init` made them this one's children.
fn take_over(daemons: &mut [Daemon], text: &str) {
    let alive = running();
    for line in text.lines() {
        let Some((name, pid)) = line.split_once(' ') else {
            continue;
        };
        let (Some(d), Ok(pid)) = (daemons.iter_mut().find(|d| d.name == name), pid.parse()) else {
            continue;
        };
        let program = d.binary.rsplit('/').next().unwrap_or(&d.binary);
        if alive.iter().any(|(p, n)| *p == pid && n == program) {
            println!("svcmgr: took over {name} (pid {pid})");
            d.pid = Some(pid);
        }
    }
}

/// A restart waiting for its backoff: a system service or a daemon (their indexes), and when.
#[derive(Clone, Copy)]
enum Due {
    Service(usize),
    Daemon(usize),
}

/// A system service ended with `code`: started again now, never, or after a backoff (`Some`:
/// how long, the caller queues it).
fn ended(s: &mut System, code: i64) -> Option<Duration> {
    s.pid = None;
    let set = |action| {
        if let Err(e) = libos::sys::set_service(s.index, action) {
            eprintln!("svcmgr: {}: {e:?}", s.name);
        }
    };
    // A logout: the next prompt.
    if s.name == "login" && code != abi::init::KILLED {
        set(abi::init::SVC_START);
        return None;
    }
    if !s.restart {
        println!(
            "svcmgr: {} ended ({code}); not restarted (restart = never)",
            s.name
        );
        set(abi::init::SVC_STOPPED);
        return None;
    }
    match crashed(&mut s.crashes, libos::now()) {
        None => {
            println!("svcmgr: {} ended 5 times in a minute; stopped", s.name);
            set(abi::init::SVC_STOPPED);
            None
        }
        Some(ms) => {
            println!(
                "svcmgr: {} ended ({code}); starting it again in {ms} ms",
                s.name
            );
            if ms == 0 {
                set(abi::init::SVC_START);
                return None;
            }
            set(abi::init::SVC_LATER);
            Some(Duration::from_millis(ms))
        }
    }
}

/// ADR-64: the running slot is on trial since `svcmgr` started at `since`. Whether
/// it still is, after confirming it or restarting the machine when it is time.
fn trial(since: Duration, services: &[System], daemons: &[Daemon]) -> bool {
    let now = libos::now();
    let recent = |c: &[Duration]| c.iter().any(|&t| now.saturating_sub(t) < WINDOW);
    let calm =
        !services.iter().any(|s| recent(&s.crashes)) && !daemons.iter().any(|d| recent(&d.crashes));
    if now.saturating_sub(since) >= CONFIRM && calm {
        let Ok(mut st) = fs::slot_state() else {
            return true;
        };
        if !st.confirm() {
            return false;
        }
        return match fs::store_slot_state(&mut st) {
            Ok(()) => {
                println!(
                    "svcmgr: slot {} confirmed: seOS {} starts from now on",
                    slots::name(st.active),
                    st.version(st.active)
                );
                false
            }
            Err(e) => {
                eprintln!("svcmgr: cannot confirm the slot: {e:?}");
                true
            }
        };
    }
    if now >= TRIAL_LIMIT {
        println!(
            "svcmgr: the new system is not confirmed 5 minutes after boot; restarting (the chooser goes back once its tries are spent)"
        );
        let e = libos::sys::reboot();
        eprintln!("svcmgr: reboot failed: {e:?}");
        return false;
    }
    true
}

/// The services' new processes (and pids), after one started.
fn refresh(services: &mut [System], policy: &[(String, bool)]) {
    let fresh = systems(policy);
    for s in services.iter_mut() {
        let f = fresh.iter().find(|f| f.name == s.name);
        s.pid = f.and_then(|f| f.pid);
        s.state = f.map_or(3, |f| f.state);
    }
}

fn main(_args: libos::Args) -> i64 {
    if libos::ids().uid != 0 {
        eprintln!("svcmgr: runs as root (init starts it)");
        return 1;
    }
    let (mut daemons, policy) = parse(&fs::read_to_string("/etc/services").unwrap_or_default());
    let mut services = systems(&policy);
    // A previous svcmgr ran: take over its daemons, start the services that ended meanwhile.
    if let Ok(text) = fs::read_to_string(STATE) {
        take_over(&mut daemons, &text);
        for s in services.iter().filter(|s| s.pid.is_none() && s.restart) {
            let mut list = [abi::ServiceInfo::default(); 16];
            let n = libos::sys::services(&mut list).unwrap_or(0);
            // Down, not stopped and not starting (`net` waits for fs to send its image).
            if list[..n].get(s.index).is_some_and(|i| i.state == 3) {
                println!("svcmgr: {} is down; starting it", s.name);
                let _ = libos::sys::set_service(s.index, abi::init::SVC_START);
            }
        }
        services = systems(&policy);
    }
    adopt(&mut daemons);
    let started: Vec<usize> = (0..daemons.len())
        .filter(|&i| daemons[i].pid.is_none() && start(&mut daemons[i]))
        .collect();
    save(&daemons);
    started.iter().for_each(|&i| announce(&daemons[i]));
    // Restarts waiting for their backoff, while `WAIT` goes on for the others.
    let mut due: Vec<(Duration, Due)> = Vec::new();
    // ADR-60: the watchdog is fed each time round, after `init` answered; the wait
    // below never lasts longer than `FEED`.
    let mut watchdog = true;
    let since = libos::now();
    let mut on_trial = fs::slot_state().is_ok_and(|s| s.on_trial());
    if on_trial {
        println!("svcmgr: this system is on trial; confirmed after a minute without a crash");
    }
    loop {
        if watchdog {
            watchdog = libos::sys::feed_watchdog() != Err(libos::Error::NotFound);
        }
        if on_trial {
            on_trial = trial(since, &services, &daemons);
        }
        let now = libos::now();
        let (ready, later): (Vec<_>, Vec<_>) = due.into_iter().partition(|&(t, _)| t <= now);
        due = later;
        for (_, what) in ready {
            match what {
                Due::Service(i) => {
                    if let Err(e) = libos::sys::set_service(services[i].index, abi::init::SVC_START)
                    {
                        eprintln!("svcmgr: {}: {e:?}", services[i].name);
                    }
                    refresh(&mut services, &policy);
                }
                Due::Daemon(i) => {
                    let started = start(&mut daemons[i]);
                    save(&daemons);
                    if started {
                        announce(&daemons[i]);
                    }
                }
            }
        }
        let next = due.iter().map(|&(t, _)| t.saturating_sub(now)).min();
        let next = (watchdog || on_trial)
            .then_some(FEED)
            .into_iter()
            .chain(next)
            .min();
        let pid = match next.map_or_else(libos::wait_any, libos::wait_any_for) {
            Ok(pid) => pid,
            Err(libos::Error::TimedOut) => continue,
            // No child at all (no service under it yet): look again in a while.
            Err(_) => {
                let _ = libos::sleep(next.unwrap_or(Duration::from_secs(1)));
                services = systems(&policy);
                continue;
            }
        };
        let code = libos::wait(pid).unwrap_or(abi::init::KILLED);
        // A service svcmgr knew by this pid; or one started since it last looked (`net`, whose
        // image comes later), found down now: init shows a service down only once it ended.
        let fresh = systems(&policy);
        let which = services
            .iter()
            .position(|s| s.pid == Some(pid))
            .or_else(|| {
                let down = fresh.iter().find(|f| f.state == 3)?;
                services.iter().position(|s| s.name == down.name)
            });
        if let Some(i) = which.filter(|_| !daemons.iter().any(|d| d.pid == Some(pid))) {
            // `init` starts some services again itself (`dmaguard`, a crashed
            // driver); already running under a new pid, there is nothing to decide.
            let name = &services[i].name;
            if fresh
                .iter()
                .any(|f| &f.name == name && f.pid.is_some_and(|p| p != pid))
            {
                refresh(&mut services, &policy);
                continue;
            }
            match ended(&mut services[i], code) {
                Some(wait) => due.push((libos::now() + wait, Due::Service(i))),
                None => refresh(&mut services, &policy),
            }
            continue;
        }
        let Some(j) = daemons.iter().position(|d| d.pid == Some(pid)) else {
            continue;
        };
        let d = &mut daemons[j];
        let code = match code {
            abi::init::KILLED => String::from("killed"),
            c => format!("exit code {c}"),
        };
        d.pid = None;
        d.log = None;
        if !d.restart {
            println!(
                "svcmgr: {} ended ({code}); not restarted (restart = never)",
                d.name
            );
            save(&daemons);
            continue;
        }
        let Some(ms) = crashed(&mut d.crashes, libos::now()) else {
            println!("svcmgr: {} ended 5 times in a minute; stopped", d.name);
            save(&daemons);
            continue;
        };
        println!(
            "svcmgr: {} ended ({code}); starting it again in {ms} ms",
            d.name
        );
        if ms > 0 {
            due.push((libos::now() + Duration::from_millis(ms), Due::Daemon(j)));
            save(&daemons);
            continue;
        }
        let started = start(d);
        save(&daemons);
        if started {
            announce(&daemons[j]);
        }
    }
}
