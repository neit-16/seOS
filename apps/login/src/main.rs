//! `/bin/login`: one binary for `login`, `sudo`, `passwd`, `useradd` and
//! `userdel`. `init` recognises this binary by its SHA-256 (built into `init`) and runs it as
//! root, remembering the user who started it (the real uid, ADR-23). Accounts are in
//! `/etc/users` (root only: `name:uid:gid:home:hash:flags`), names in `/etc/names` (for
//! everyone: `name:uid:gid:home`), groups in `/etc/groups` (`name:gid:member,member`).
//! Passwords are hashed with Argon2id and a random salt; never stored in clear.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::RefCell;
use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;

use libos::{Command, eprintln, print, println};

libos::entry!(main);

const USERS: &str = "/etc/users";
const NAMES: &str = "/etc/names";
const GROUPS: &str = "/etc/groups";
/// Argon2id cost: 8 MiB of memory and 3 passes (about 0.2 s here; the plan's limits are
/// 8 MiB and 1 s per login).
const M_COST_KIB: u32 = 8192;
const T_COST: u32 = 3;
const LOCK_AFTER: u32 = 5;
const LOCK_FOR: Duration = Duration::from_secs(30);

#[derive(Clone)]
struct Account {
    name: String,
    uid: u32,
    gid: u32,
    home: String,
    hash: String,
    /// `change`: a new password must be chosen at the next login.
    flags: String,
}

fn load() -> Vec<Account> {
    libos::fs::read_to_string(USERS)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.starts_with('#') && !l.is_empty())
        .filter_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            Some(Account {
                name: f.first()?.to_string(),
                uid: f.get(1)?.parse().ok()?,
                gid: f.get(2)?.parse().ok()?,
                home: f.get(3)?.to_string(),
                hash: f.get(4)?.to_string(),
                flags: f.get(5).unwrap_or(&"-").to_string(),
            })
        })
        .collect()
}

/// Writes all accounts: `/etc/users` (mode 600) and `/etc/names`, each through a temporary file
/// renamed over the old one, so a crash leaves either the old or the new file.
fn store(accounts: &[Account]) -> libos::Result<()> {
    let mut users = String::from("# name:uid:gid:home:argon2id$m=KiB,t=passes$salt$hash:flags\n");
    let mut names = String::from("# name:uid:gid:home (readable by everyone; see /etc/users)\n");
    for a in accounts {
        users.push_str(&alloc::format!(
            "{}:{}:{}:{}:{}:{}\n",
            a.name,
            a.uid,
            a.gid,
            a.home,
            a.hash,
            a.flags
        ));
        names.push_str(&alloc::format!(
            "{}:{}:{}:{}\n",
            a.name,
            a.uid,
            a.gid,
            a.home
        ));
    }
    replace(USERS, users.as_bytes(), 0o600)?;
    replace(NAMES, names.as_bytes(), 0o644)
}

fn replace(path: &str, data: &[u8], perm: u16) -> libos::Result<()> {
    let tmp = alloc::format!("{path}.new");
    let mut f = libos::fs::File::create(&tmp)?;
    libos::fs::chmod(&tmp, perm)?;
    f.write_all(data)?;
    drop(f);
    libos::fs::rename(&tmp, path)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| alloc::format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

fn argon(m: u32, t: u32, password: &str, salt: &[u8]) -> Option<[u8; 32]> {
    let params = argon2::Params::new(m, t, 1, Some(32)).ok()?;
    let a = argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params);
    let mut out = [0u8; 32];
    a.hash_password_into(password.as_bytes(), salt, &mut out)
        .ok()?;
    Some(out)
}

/// `argon2id$m=8192,t=3$<salt hex>$<hash hex>` with a fresh random salt.
fn hash(password: &str) -> Option<String> {
    let mut salt = [0u8; 16];
    libos::random(&mut salt).ok()?;
    let out = argon(M_COST_KIB, T_COST, password, &salt)?;
    Some(alloc::format!(
        "argon2id$m={M_COST_KIB},t={T_COST}${}${}",
        hex(&salt),
        hex(&out)
    ))
}

/// Checks `password` against a stored hash, in constant time for the comparison.
fn verify(stored: &str, password: &str) -> bool {
    let parts: Vec<&str> = stored.split('$').collect();
    let [algo, params, salt, want] = parts[..] else {
        return false;
    };
    if algo != "argon2id" {
        return false;
    }
    let get = |key: &str| {
        params
            .split(',')
            .find_map(|p| p.strip_prefix(key)?.strip_prefix('='))
            .and_then(|v| v.parse::<u32>().ok())
    };
    let (Some(m), Some(t), Some(salt), Some(want)) = (get("m"), get("t"), unhex(salt), unhex(want))
    else {
        return false;
    };
    let Some(got) = argon(m, t, password, &salt) else {
        return false;
    };
    want.len() == got.len() && want.iter().zip(&got).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

/// The login screen asks the questions: set by `login` when there is a screen;
/// `sudo` and `passwd` ask on their terminal.
static GREETER: AtomicBool = AtomicBool::new(false);

/// The last message, shown on the login screen above the next question.
struct Message(RefCell<String>);
// SAFETY: login is single-threaded.
unsafe impl Sync for Message {}
static MESSAGE: Message = Message(RefCell::new(String::new()));

/// A message: `text` on the terminal, `screen` (Vietnamese) on the login screen.
fn say(text: &str) {
    eprintln!("{text}");
    *MESSAGE.0.borrow_mut() = text.into();
}

/// Asks on the login screen; the message shown goes with it.
fn ask(label: &str, secret: bool) -> Option<String> {
    let message = core::mem::take(&mut *MESSAGE.0.borrow_mut());
    libos::gfx::ask(label, &message, secret).ok()
}

/// The screen's label for each terminal prompt.
fn label_of(prompt: &str) -> &'static str {
    match prompt {
        "New password: " => "New password",
        "Retype new password: " => "Retype new password",
        _ => "Password",
    }
}

/// Reads a line without echoing it (raw console input); Backspace edits, Ctrl+C gives `None`.
fn read_secret(prompt: &str) -> Option<String> {
    if GREETER.load(Ordering::Relaxed) {
        // Raw first, as below: a password typed before the question is not echoed.
        let _ = libos::set_raw(true);
        print!("{prompt}");
        let answer = ask(label_of(prompt), true);
        let _ = libos::set_raw(false);
        return answer;
    }
    // Raw first: switching modes drops what was typed, and keys may follow the prompt at once.
    libos::set_raw(true).ok()?;
    print!("{prompt}");
    let mut line: Vec<u8> = Vec::new();
    let mut buf = [0u8; 64];
    let result = 'read: loop {
        let Ok(n) = libos::read_stdin(&mut buf) else {
            break None;
        };
        for &b in &buf[..n] {
            match b {
                b'\r' | b'\n' => break 'read Some(()),
                0x03 => break 'read None,
                0x7f | 0x08 => {
                    line.pop();
                }
                0x20.. if line.len() < 256 => line.push(b),
                _ => {}
            }
        }
    };
    let _ = libos::set_raw(false);
    println!();
    result.and_then(|()| String::from_utf8(line).ok())
}

/// Asks for a new password twice; `None` if they differ or it is too short.
fn new_password(old: Option<&str>) -> Option<String> {
    let first = read_secret("New password: ")?;
    if first.chars().count() < 4 {
        say("The password must have at least 4 characters.");
        return None;
    }
    if old == Some(first.as_str()) {
        say("The new password must differ from the old one.");
        return None;
    }
    let second = read_secret("Retype new password: ")?;
    if first != second {
        say("The passwords do not match.");
        return None;
    }
    Some(first)
}

fn set_password(name: &str, password: &str) -> bool {
    let mut accounts = load();
    let Some(a) = accounts.iter_mut().find(|a| a.name == name) else {
        return false;
    };
    let Some(h) = hash(password) else {
        eprintln!("cannot hash the password (no random numbers)");
        return false;
    };
    a.hash = h;
    a.flags = "-".into();
    match store(&accounts) {
        Ok(()) => true,
        Err(e) => {
            eprintln!("cannot write {USERS}: {e:?}");
            false
        }
    }
}

fn main(args: libos::Args) -> i64 {
    let all: Vec<&str> = args.iter().collect();
    let name = all
        .first()
        .map_or("login", |a| a.rsplit('/').next().unwrap_or(a));
    let rest = all.get(1..).unwrap_or(&[]);
    if libos::ids().uid != 0 {
        eprintln!(
            "{name}: not running with the privileges it needs (this is not the system's /bin/login)"
        );
        return 1;
    }
    match name {
        "sudo" => sudo(rest),
        "passwd" => passwd(rest),
        "useradd" => useradd(rest),
        "userdel" => userdel(rest),
        _ => login(rest.contains(&"--metrics")),
    }
}

/// The login screen: forever, as the console's leader (`init` restarts it if it ends).
/// A line in the system log, if the log exists: `fs` creates it with the right owner
/// and mode, so a missing one is not created here.
fn audit(what: core::fmt::Arguments) {
    const LOG: &str = "/var/log/system.log";
    if libos::fs::metadata(LOG).is_ok()
        && let Ok(mut f) = libos::fs::File::append(LOG)
    {
        let ms = libos::now().as_millis();
        let line = alloc::format!("[{:>6}.{:03}] NOTICE {what}\n", ms / 1000, ms % 1000);
        let _ = f.write_all(line.as_bytes());
    }
}

/// The screen size from `/etc/ui` (`width = …`, `height = …`). Without the file or a
/// screen, nothing changes; the same size again costs nothing.
fn screen_mode() {
    let Ok(text) = libos::fs::read_to_string("/etc/ui") else {
        return;
    };
    let (mut w, mut h) = (None, None);
    for line in text.lines().map(str::trim).filter(|l| !l.starts_with('#')) {
        match line
            .split_once('=')
            .map(|(k, v)| (k.trim(), v.trim().parse::<u16>()))
        {
            Some(("width", Ok(v))) => w = Some(v),
            Some(("height", Ok(v))) => h = Some(v),
            None if line.is_empty() => {}
            _ => eprintln!("login: /etc/ui: cannot read {line:?}"),
        }
    }
    if let (Some(w), Some(h)) = (w, h)
        && let Err(e) = libos::gfx::set_mode(w, h)
        && e != libos::Error::NotFound
    {
        let why = match e {
            libos::Error::NoMemory => "too large for ui's memory (raise it in /etc/services)",
            _ => "not supported (at least 640 x 480)",
        };
        eprintln!("login: /etc/ui: screen {w} x {h} {why}; keeping the current size");
    }
}

/// the daemons' supervisor, once: at boot (login starts again after each logout, and
/// `svcd` keeps running).
fn start_daemons() {
    let mut procs = [abi::ProcInfo::default(); 64];
    let n = libos::sys::ps(&mut procs).unwrap_or(0);
    let running = procs[..n]
        .iter()
        .any(|p| p.name.starts_with(b"svcd\0") || &p.name[..] == b"svcd");
    if running || libos::fs::metadata("/sbin/svcd").is_err() {
        return;
    }
    if let Err(e) = Command::new("/sbin/svcd").focus(false).cwd("/").spawn() {
        eprintln!("cannot start svcd: {e:?}");
    }
}

fn login(metrics: bool) -> i64 {
    start_daemons();
    let mut failures = 0;
    let mut first = true;
    // With a screen, the login screen asks; the serial console still sees the same
    // prompts, and what is typed there answers too.
    let screen = libos::gfx::screen_size().is_ok();
    GREETER.store(screen, Ordering::Relaxed);
    loop {
        // Every login screen: a size changed in /etc/ui shows after logging out.
        screen_mode();
        print!("\nseOS login: ");
        if metrics && first {
            // Boot to the login screen; test builds only.
            println!("\nMETRIC prompt_us={}", libos::now().as_micros());
            print!("seOS login: ");
        }
        first = false;
        let mut buf = [0u8; 64];
        let name = if screen {
            match ask("User name", false) {
                Some(n) => String::from(n.trim()),
                None => continue,
            }
        } else {
            match libos::read_line(&mut buf) {
                Ok(n) => String::from(n.trim()),
                Err(_) => continue,
            }
        };
        if name.is_empty() {
            continue;
        }
        let Some(password) = read_secret("Password: ") else {
            continue;
        };
        let accounts = load();
        let account = accounts.iter().find(|a| a.name == name).cloned();
        // An unknown name costs the same as a wrong password, and gets the same message.
        let start = libos::now();
        let ok = match &account {
            Some(a) => verify(&a.hash, &password),
            None => {
                let _ = argon(M_COST_KIB, T_COST, &password, &[0; 16]);
                false
            }
        };
        if metrics {
            println!(
                "METRIC login_hash_us={}",
                (libos::now() - start).as_micros()
            );
        }
        let Some(a) = account.filter(|_| ok) else {
            failures += 1;
            audit(format_args!("login: failed for {name:?}"));
            say("Login incorrect");
            if failures >= LOCK_AFTER {
                println!(
                    "Too many failed attempts: wait {} seconds.",
                    LOCK_FOR.as_secs()
                );
                let _ = libos::sleep(LOCK_FOR);
                failures = 0;
            }
            continue;
        };
        failures = 0;
        audit(format_args!("login: {} (uid {})", a.name, a.uid));
        if a.flags.contains("change") {
            say("You must choose a new password.");
            let changed = loop {
                match new_password(Some(&password)) {
                    Some(p) => break set_password(&a.name, &p),
                    None => println!("Try again."),
                }
            };
            if !changed {
                continue;
            }
            println!("Password changed.");
        }
        session(&a);
    }
}

/// Runs the user's shell in their home directory, as them, until it ends (`logout`/`exit`).
fn session(a: &Account) {
    let env: Vec<(String, String)> = [
        ("HOME", a.home.as_str()),
        ("USER", a.name.as_str()),
        ("PATH", "/bin"),
    ]
    .iter()
    .map(|&(k, v)| (k.into(), v.into()))
    .collect();
    let home = if libos::fs::metadata(&a.home).is_ok() {
        a.home.as_str()
    } else {
        "/"
    };
    let started = Command::new("/bin/shell")
        .user(a.uid, a.gid)
        .cwd(home)
        .envs(env.clone())
        .spawn();
    let shell = match started {
        Ok(pid) => pid,
        Err(e) => {
            eprintln!("cannot start the shell: {e:?}");
            return;
        }
    };
    // With a screen, the desktop too; logging out there ends the shell.
    let mut desktop = None;
    if GREETER.load(Ordering::Relaxed) {
        let started = Command::new("/bin/session")
            .session()
            .arg(&shell.to_string())
            .user(a.uid, a.gid)
            .cwd(home)
            .envs(env)
            .focus(false)
            .spawn();
        match started {
            Ok(pid) => desktop = Some(pid),
            Err(e) => eprintln!("cannot start the desktop: {e:?}"),
        }
    }
    let _ = libos::wait(shell);
    // shortcut: root's other programs (uid 0, like the system's) stay; only its desktop ends.
    if let Some(pid) = desktop {
        let _ = libos::sys::kill(pid);
    }
    // Logging out ends everything the user still runs.
    let mut procs = [libos::abi::ProcInfo::default(); 128];
    let n = libos::sys::ps(&mut procs).unwrap_or(0);
    for p in procs[..n].iter().filter(|p| p.uid == a.uid && a.uid != 0) {
        let _ = libos::sys::kill(p.pid);
    }
}

fn is_admin(name: &str) -> bool {
    libos::fs::read_to_string(GROUPS)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            (f.first() == Some(&"admin")).then(|| f.get(2).copied().unwrap_or(""))
        })
        .any(|members| members.split(',').any(|m| m == name))
}

fn name_of(uid: u32) -> Option<Account> {
    load().into_iter().find(|a| a.uid == uid)
}

/// `sudo <command> [args]`: an administrator types their own password again, and the command
/// runs as root.
fn sudo(args: &[&str]) -> i64 {
    let Some((cmd, rest)) = args.split_first() else {
        eprintln!("usage: sudo <command> [arguments]");
        return 2;
    };
    let real = libos::ids().real_uid;
    if real != 0 {
        let Some(me) = name_of(real) else {
            eprintln!("sudo: unknown user {real}");
            return 1;
        };
        if !is_admin(&me.name) {
            eprintln!("sudo: {} is not allowed to run commands as root", me.name);
            audit(format_args!(
                "sudo: {} refused (not in admin): {cmd}",
                me.name
            ));
            return 1;
        }
        let mut ok = false;
        for _ in 0..3 {
            match read_secret(&alloc::format!("[sudo] password for {}: ", me.name)) {
                Some(p) if verify(&me.hash, &p) => {
                    ok = true;
                    break;
                }
                Some(_) => println!("Sorry, try again."),
                None => return 1,
            }
        }
        if !ok {
            eprintln!("sudo: 3 incorrect password attempts");
            audit(format_args!("sudo: {}: 3 incorrect passwords", me.name));
            return 1;
        }
        audit(format_args!("sudo: {} runs {cmd}", me.name));
    }
    match Command::new(cmd).args(rest).user(0, 0).spawn() {
        Ok(pid) => match libos::wait(pid) {
            Ok(abi::init::KILLED) => 130,
            Ok(code) => code,
            Err(_) => 1,
        },
        Err(e) => {
            eprintln!("sudo: {cmd}: {e:?}");
            127
        }
    }
}

/// `passwd`: changes the password of the user who runs it (root: of any user, `passwd <name>`).
fn passwd(args: &[&str]) -> i64 {
    let real = libos::ids().real_uid;
    let target = match (args.first(), real) {
        (Some(n), 0) => load().into_iter().find(|a| a.name == *n),
        (Some(_), _) => {
            eprintln!("passwd: only root changes another user's password");
            return 1;
        }
        (None, uid) => name_of(uid),
    };
    let Some(a) = target else {
        eprintln!("passwd: no such user");
        return 1;
    };
    let mut old = None;
    if real != 0 {
        match read_secret("Current password: ") {
            Some(p) if verify(&a.hash, &p) => old = Some(p),
            _ => {
                eprintln!("passwd: authentication failed");
                return 1;
            }
        }
    }
    let Some(p) = new_password(old.as_deref()) else {
        return 1;
    };
    if set_password(&a.name, &p) {
        println!("passwd: password changed for {}", a.name);
        0
    } else {
        1
    }
}

/// `useradd <name>` (root only; administrators use `sudo useradd`): a new user in group
/// `users` with a home directory, who must choose a password at the first login.
fn useradd(args: &[&str]) -> i64 {
    if libos::ids().real_uid != 0 {
        eprintln!("useradd: only root adds users (try sudo useradd)");
        return 1;
    }
    let [name] = args else {
        eprintln!("usage: useradd <name>");
        return 2;
    };
    let valid = !name.is_empty()
        && name.len() <= 16
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && !name.as_bytes()[0].is_ascii_digit();
    if !valid {
        eprintln!(
            "useradd: a name is 1-16 lowercase letters, digits or _, not starting with a digit"
        );
        return 2;
    }
    let mut accounts = load();
    if accounts.iter().any(|a| a.name == *name) {
        eprintln!("useradd: {name} already exists");
        return 1;
    }
    let uid = accounts
        .iter()
        .map(|a| a.uid)
        .filter(|&u| u >= 1000)
        .max()
        .map_or(1000, |u| u + 1);
    println!("Initial password for {name} (they must change it at the first login):");
    let Some(p) = new_password(None) else {
        return 1;
    };
    let Some(h) = hash(&p) else {
        return 1;
    };
    let home = alloc::format!("/home/{name}");
    accounts.push(Account {
        name: String::from(*name),
        uid,
        gid: 100,
        home: home.clone(),
        hash: h,
        flags: "change".into(),
    });
    let result = store(&accounts)
        .and_then(|()| match libos::fs::create_dir(&home) {
            Ok(()) | Err(libos::Error::Exists) => Ok(()),
            Err(e) => Err(e),
        })
        .and_then(|()| libos::fs::chown(&home, uid, 100));
    match result {
        Ok(()) => {
            println!("useradd: {name} (uid {uid}), home {home}");
            0
        }
        Err(e) => {
            eprintln!("useradd: {e:?}");
            1
        }
    }
}

/// `userdel <name>` (root only): removes the account and its group memberships; the home
/// directory stays.
fn userdel(args: &[&str]) -> i64 {
    if libos::ids().real_uid != 0 {
        eprintln!("userdel: only root removes users (try sudo userdel)");
        return 1;
    }
    let [name] = args else {
        eprintln!("usage: userdel <name>");
        return 2;
    };
    if *name == "root" {
        eprintln!("userdel: root cannot be removed");
        return 1;
    }
    let mut accounts = load();
    let before = accounts.len();
    accounts.retain(|a| a.name != *name);
    if accounts.len() == before {
        eprintln!("userdel: no user {name}");
        return 1;
    }
    let groups: String = libos::fs::read_to_string(GROUPS)
        .unwrap_or_default()
        .lines()
        .map(|l| {
            let mut f: Vec<String> = l.split(':').map(String::from).collect();
            if f.len() == 3 {
                f[2] = f[2]
                    .split(',')
                    .filter(|m| m != name)
                    .collect::<Vec<_>>()
                    .join(",");
            }
            let mut line = f.join(":");
            line.push('\n');
            line
        })
        .collect();
    match store(&accounts).and_then(|()| replace(GROUPS, groups.as_bytes(), 0o644)) {
        Ok(()) => {
            println!("userdel: {name} removed (its home directory stays)");
            0
        }
        Err(e) => {
            eprintln!("userdel: {e:?}");
            1
        }
    }
}
