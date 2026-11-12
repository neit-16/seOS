//! The shell: a prompt with line editing, history and completion; built-in commands;
//! runs programs and waits for them. Console input is raw: the shell edits lines itself
//! (`crates/cmdline`). `init` restarts it whenever it ends.
#![no_std]
#![no_main]

extern crate alloc;

mod files;

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use cmdline::{Action, Completion, Decoder, Editor};
use libos::{eprintln, print, println};

libos::entry!(main);

const BUILTINS: &[(&str, &str)] = &[
    ("help", "list the commands"),
    ("echo", "print its arguments"),
    ("clear", "clear the screen"),
    ("history", "show the last 100 commands"),
    ("ps", "list processes: PID, state, memory, name"),
    ("kill", "end a process: kill <pid>"),
    ("uptime", "time since boot"),
    ("date", "current date and time (UTC)"),
    ("free", "memory: total, used, free"),
    ("lspci", "list PCI devices"),
    ("ls", "list a directory: ls [-l] [path]"),
    ("cd", "change directory: cd [path]"),
    ("pwd", "print the current directory"),
    ("cat", "print files: cat <file>..."),
    ("touch", "create empty files: touch <file>..."),
    ("mkdir", "create directories: mkdir <dir>..."),
    (
        "rm",
        "remove files, or directories with -r: rm [-r] <path>...",
    ),
    ("mv", "move or rename: mv <from> <to>"),
    ("cp", "copy a file: cp <from> <to>"),
    ("df", "disk size and free space"),
    ("sync", "write cached file data to the disk"),
    ("shutdown", "power the machine off"),
    ("reboot", "restart the machine"),
    ("exit", "leave the shell (it starts again)"),
];

/// `$?` after a program ended by Ctrl+C or a fault, as in other shells.
const KILLED_STATUS: i64 = 130;

struct Shell {
    editor: Editor,
    programs: Vec<String>,
    /// Exit code of the last command (`$?`).
    status: i64,
    /// The current directory (absolute).
    cwd: String,
}

fn flush(out: &mut Vec<u8>) {
    if !out.is_empty() {
        print!("{}", core::str::from_utf8(out).unwrap_or(""));
        out.clear();
    }
}

fn main(args: libos::Args) -> i64 {
    let metrics = args.iter().any(|a| a == "--metrics");
    if libos::set_raw(true).is_err() {
        eprintln!("shell: no console");
        return 1;
    }
    let programs = libos::programs()
        .map(|p| p.map(String::from).collect())
        .unwrap_or_default();
    let mut shell = Shell {
        editor: Editor::new("> ", 1024, 100),
        programs,
        status: 0,
        cwd: String::from("/"),
    };
    println!("Welcome to seOS. Type 'help' for the list of commands.");
    if metrics {
        // Boot to prompt; test builds only.
        println!("METRIC prompt_us={}", libos::now().as_micros());
    }
    let (mut decoder, mut out) = (Decoder::default(), Vec::new());
    shell.prompt(&mut out);
    flush(&mut out);
    let mut buf = [0u8; 256];
    loop {
        let Ok(n) = libos::read_stdin(&mut buf) else {
            continue;
        };
        for &b in &buf[..n] {
            let Some(key) = decoder.feed(b) else {
                continue;
            };
            match shell.editor.key(key, &mut out) {
                Action::Submit(line) => {
                    flush(&mut out);
                    shell.run(&line);
                    shell.prompt(&mut out);
                }
                Action::Interrupt => shell.prompt(&mut out),
                Action::Complete => shell.complete(&mut out),
                Action::Clear => {
                    out.extend_from_slice(b"\x1b[2J\x1b[H");
                    shell.editor.insert("", &mut out);
                }
                Action::Eof | Action::None => {}
            }
        }
        flush(&mut out);
    }
}

impl Shell {
    /// The prompt shows the current directory: `/docs> `.
    fn prompt(&mut self, out: &mut Vec<u8>) {
        self.editor.set_prompt(&alloc::format!("{}> ", self.cwd));
        self.editor.prompt(out);
    }

    fn commands(&self) -> impl Iterator<Item = &str> {
        BUILTINS
            .iter()
            .map(|&(n, _)| n)
            .chain(self.programs.iter().map(String::as_str))
    }

    fn complete(&mut self, out: &mut Vec<u8>) {
        let (word, first) = self.editor.word();
        if !first {
            return;
        }
        let names: Vec<&str> = self.commands().collect();
        match cmdline::complete(&word, names.into_iter()) {
            Completion::None => out.push(0x07),
            Completion::One(rest) => self.editor.insert(&rest, out),
            Completion::Many(_, extra) if !extra.is_empty() => self.editor.insert(&extra, out),
            Completion::Many(list, _) => {
                out.push(b'\n');
                out.extend_from_slice(list.join("  ").as_bytes());
                out.push(b'\n');
                self.editor.insert("", out);
            }
        }
    }

    fn run(&mut self, line: &str) {
        let words = match cmdline::split(line) {
            Ok(w) => w,
            Err(_) => {
                eprintln!("unterminated quote");
                self.status = 2;
                return;
            }
        };
        let status = self.status.to_string();
        let words: Vec<String> = words
            .into_iter()
            .map(|w| w.replace("$?", &status))
            .collect();
        let Some((cmd, args)) = words.split_first() else {
            return;
        };
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let code = match cmd.as_str() {
            "echo" => files::echo_redirect(&self.cwd, &args),
            _ => None,
        }
        .or_else(|| files::run(&mut self.cwd, cmd, &args));
        self.status = match code.or_else(|| self.builtin(cmd, &args)) {
            Some(code) => code,
            None if self.programs.iter().any(|p| p == cmd) => self.program(cmd, &args),
            None => {
                eprintln!("command not found: {cmd}");
                127
            }
        };
    }

    /// Runs a program in the foreground (it gets the console's input) and waits for it.
    fn program(&self, name: &str, args: &[&str]) -> i64 {
        let pid = match libos::spawn(name, args) {
            Ok(pid) => pid,
            Err(e) => {
                eprintln!("{name}: cannot start: {e:?}");
                return 126;
            }
        };
        match libos::wait(pid) {
            Ok(abi::init::KILLED) => KILLED_STATUS,
            Ok(code) => code,
            Err(e) => {
                eprintln!("{name}: {e:?}");
                1
            }
        }
    }

    fn builtin(&self, cmd: &str, args: &[&str]) -> Option<i64> {
        Some(match cmd {
            "help" => {
                println!("Commands:");
                for (name, what) in BUILTINS {
                    println!("  {name:<10} {what}");
                }
                println!("Programs (type a name to run it; Ctrl+C stops it):");
                println!("  {}", self.programs.join(" "));
                println!(
                    "Keys: arrows/Home/End edit, Up/Down history, Tab completes. $? is the last exit code."
                );
                0
            }
            "echo" => {
                println!("{}", args.join(" "));
                0
            }
            "clear" => {
                print!("\x1b[2J\x1b[H");
                0
            }
            "history" => {
                for (i, h) in self.editor.history().enumerate() {
                    println!("{:>4}  {h}", i + 1);
                }
                0
            }
            "ps" => ps(),
            "kill" => match args.first().and_then(|p| p.parse().ok()) {
                Some(pid) => match libos::kill(pid) {
                    Ok(()) => 0,
                    Err(_) => {
                        eprintln!("kill: no such process: {pid}");
                        1
                    }
                },
                None => {
                    eprintln!("usage: kill <pid>");
                    2
                }
            },
            "uptime" => {
                let s = libos::now().as_secs();
                println!("up {}h {:02}m {:02}s", s / 3600, s / 60 % 60, s % 60);
                0
            }
            "date" => {
                let (y, mo, d, h, mi, s) = civil(libos::wall_clock().unwrap_or(0));
                println!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02} UTC");
                0
            }
            "free" => match libos::meminfo() {
                Ok(m) => {
                    let kib = |b: u64| b / 1024;
                    println!("{:>12} {:>12} {:>12}", "total", "used", "free");
                    println!(
                        "{:>9} KiB {:>9} KiB {:>9} KiB",
                        kib(m.total),
                        kib(m.total - m.free),
                        kib(m.free)
                    );
                    0
                }
                Err(e) => {
                    eprintln!("free: {e:?}");
                    1
                }
            },
            "lspci" => lspci(),
            "shutdown" => {
                println!("Powering off.");
                eprintln!("shutdown failed: {:?}", libos::shutdown());
                1
            }
            "reboot" => {
                println!("Restarting.");
                eprintln!("reboot failed: {:?}", libos::reboot());
                1
            }
            "exit" => libos::exit(args.first().and_then(|c| c.parse().ok()).unwrap_or(0)),
            _ => return None,
        })
    }
}

fn ps() -> i64 {
    let mut procs = [abi::ProcInfo::default(); 64];
    let Ok(n) = libos::ps(&mut procs) else {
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

fn lspci() -> i64 {
    let mut list = [abi::PciInfo::default(); 32];
    let n = match libos::pci_devices(&mut list) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("lspci: {e:?}");
            return 1;
        }
    };
    for d in &list[..n] {
        let kind = match d.class >> 8 {
            0x0108 => "NVMe",
            0x0200 => "Ethernet",
            0x0300 => "display",
            0x0600 => "host bridge",
            0x0604 => "PCI bridge",
            0x0c03 => "USB",
            _ => "",
        };
        print!(
            "00:{:02x}.{}  {:04x}:{:04x}  class {:06x}  {kind:<12}",
            d.bdf >> 3,
            d.bdf & 7,
            d.vendor,
            d.device,
            d.class
        );
        if d.irq != 0 {
            print!("  irq {}", d.irq);
        }
        for (k, (&addr, &len)) in d.bar.iter().zip(&d.bar_len).enumerate() {
            if len != 0 {
                print!("  bar{k} {addr:#x}+{}K", len / 1024);
            }
        }
        println!();
    }
    0
}

/// Seconds since 1970 to (year, month, day, hour, minute, second), proleptic Gregorian (UTC).
pub fn civil(secs: u64) -> (u64, u64, u64, u64, u64, u64) {
    let (days, rem) = ((secs / 86_400) as i64, secs % 86_400);
    // Howard Hinnant's days-to-civil algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (
        y as u64,
        m as u64,
        d as u64,
        rem / 3600,
        rem / 60 % 60,
        rem % 60,
    )
}
