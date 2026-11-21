//! The desktop session: started by `login` with the user's shell; shows the
//! desktop, starts what the user picks in the menu, and on log out ends the shell (so `login`
//! takes over) after the programs it started.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use libos::gfx::{self, Request};
use libos::{Command, Pid};

/// One line of `/etc/apps`: `name | command [args] | icon`, the icon optional.
pub struct Entry {
    pub name: String,
    pub command: String,
    pub icon: String,
}

pub fn parse(text: &str) -> Vec<Entry> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let mut f = l.split('|').map(str::trim);
            let (name, command) = (f.next()?, f.next()?);
            (!name.is_empty() && !command.is_empty()).then(|| Entry {
                name: name.into(),
                command: command.into(),
                icon: f.next().unwrap_or("").into(),
            })
        })
        .collect()
}

pub fn session(shell: Option<Pid>) -> i64 {
    let apps = parse(&libos::fs::read_to_string("/etc/apps").unwrap_or_default());
    let menu: Vec<String> = apps
        .iter()
        .map(|a| match a.icon.as_str() {
            "" => a.name.clone(),
            icon => alloc::format!("{icon} {}", a.name),
        })
        .collect();
    let names: Vec<&str> = menu.iter().map(String::as_str).collect();
    let user = libos::var("USER").unwrap_or("?");
    if let Err(e) = gfx::desktop(user, &names) {
        libos::eprintln!("session: no desktop ({e:?})");
        return 1;
    }
    let mut started: Vec<Pid> = Vec::new();
    loop {
        match gfx::next_request() {
            Ok(Request::Launch(i)) => {
                let Some(a) = apps.get(i) else { continue };
                let mut words = a.command.split_whitespace();
                let Some(program) = words.next() else {
                    continue;
                };
                let args: Vec<&str> = words.collect();
                let spawned = libos::which(program)
                    .and_then(|path| Command::new(&path).args(&args).focus(false).spawn());
                match spawned {
                    Ok(pid) => started.push(pid),
                    Err(e) => libos::eprintln!("session: {}: {e:?}", a.command),
                }
            }
            Ok(Request::Shutdown) => {
                let e = libos::sys::shutdown();
                libos::eprintln!("session: power off: {e:?}");
            }
            Ok(Request::Reboot) => {
                let e = libos::sys::reboot();
                libos::eprintln!("session: restart: {e:?}");
            }
            Ok(Request::Logout) => break,
            // `ui` was restarted (its new self knows no desktop): show it again.
            Err(_) => {
                let back = (0..50).any(|_| {
                    let _ = libos::sleep(core::time::Duration::from_millis(100));
                    gfx::desktop(user, &names).is_ok()
                });
                if !back {
                    break;
                }
            }
        }
    }
    for pid in started {
        let _ = libos::sys::kill(pid);
    }
    // `login` waits for the shell: ending it ends the session (login ends the rest).
    if let Some(pid) = shell {
        let _ = libos::sys::kill(pid);
    }
    0
}

/// `terminal [command line]`: a Terminal window running the shell. With a command line
/// (File Manager runs a `.wasm` file so), the window runs it first and says its
/// exit code, then the shell takes over: the output stays in view.
pub fn terminal(line: &str) -> i64 {
    let title = if line.is_empty() {
        String::from("Terminal")
    } else {
        format!("Terminal: {line}")
    };
    let tty = match gfx::open_terminal(&title) {
        Ok(t) => t,
        Err(e) => {
            libos::eprintln!("terminal: {e:?}");
            return 1;
        }
    };
    let home = libos::var("HOME").unwrap_or("/");
    if !line.is_empty() {
        // `$?` right after the line: an `echo` before it would report its own 0.
        let first = format!("{line}; echo \"[exit code $?]\"");
        if let Ok(pid) = Command::new("/bin/shell")
            .args(&["-c", &first])
            .tty(tty)
            .cwd(home)
            .focus(true)
            .spawn()
        {
            let _ = libos::wait(pid);
        }
    }
    match Command::new("/bin/shell")
        .tty(tty)
        .cwd(home)
        .focus(true)
        .spawn()
    {
        Ok(pid) => {
            let _ = libos::wait(pid);
            0
        }
        Err(e) => {
            libos::eprintln!("terminal: shell: {e:?}");
            1
        }
    }
}
