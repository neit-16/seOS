//! `/bin/core`: the basic commands in one multi-call binary (ADR-11). `/bin/ls` and
//! the others are stubs holding `#!/bin/core`; the name typed (`argv[0]`) picks the command.
//! `core <command> ...` works too. Every command takes `--help`, exits 0 on success and
//! processes data as a stream in fixed memory (`sort` excepted: it holds its input, up to 4 MiB).
#![no_std]
#![no_main]

extern crate alloc;

mod diag;
mod edit;
mod files;
mod net;
mod sftp;
mod sys;
mod text;
mod update;
mod usbdisk;
mod users;

use alloc::string::String;
use alloc::vec::Vec;

use libos::{Error, eprintln, println};

libos::entry!(main);

/// `name<TAB>description` lines; xtask reads the same file to make the stubs.
const COMMANDS: &str = include_str!("../commands.txt");

fn commands() -> impl Iterator<Item = (&'static str, &'static str)> {
    COMMANDS
        .lines()
        .filter(|l| !l.starts_with('#') && !l.is_empty())
        .filter_map(|l| l.split_once('\t'))
}

fn main(args: libos::Args) -> i64 {
    let all: Vec<&str> = args.iter().collect();
    let mut name = all
        .first()
        .map_or("core", |a| a.rsplit('/').next().unwrap_or(a));
    let mut rest = all.get(1..).unwrap_or(&[]);
    if name == "core" {
        match rest.split_first() {
            Some((cmd, more)) => (name, rest) = (cmd, more),
            None => {
                println!("usage: core <command> [arguments]; commands:");
                for (c, what) in commands() {
                    println!("  {c:<9} {what}");
                }
                return 2;
            }
        }
    }
    let Some((_, what)) = commands().find(|&(c, _)| c == name) else {
        eprintln!("core: no command {name}");
        return 127;
    };
    if rest.contains(&"--help") {
        println!("{name}: {what}");
        return 0;
    }
    match name {
        "cat" | "cmp" | "logs" | "cp" | "df" | "ls" | "mkdir" | "mv" | "rm" | "touch" | "find" => {
            files::run(name, rest)
        }
        "grep" | "head" | "tail" | "wc" | "sort" | "uniq" => text::run(name, rest),
        "chmod" | "chown" | "id" | "whoami" => users::run(name, rest),
        "ifconfig" | "ping" | "nc" | "ss" | "ip" | "hostname" => net::run(name, rest),
        "dig" | "traceroute" | "capture" | "netperf" | "fw" => diag::run(name, rest),
        "sftp-server" => sftp::run(rest),
        "edit" => edit::run(rest),
        "usbdisk" => usbdisk::run(rest),
        "update" => update::run(rest),
        _ => sys::run(name, rest),
    }
}

fn message(e: Error) -> &'static str {
    match e {
        Error::NotFound => "no such file or directory",
        Error::Exists => "already exists",
        Error::NotDir => "not a directory",
        Error::IsDir => "is a directory",
        Error::NotEmpty => "directory not empty",
        Error::NoSpace => "disk full",
        Error::TooLarge => "too large",
        Error::NotPermitted => "permission denied",
        Error::NotExecutable => "not a valid program",
        Error::NoMemory => "out of memory",
        Error::TimedOut => "timed out",
        Error::Refused => "connection refused",
        Error::Closed => "connection closed",
        Error::Loop => "a symbolic link (not followed)",
        _ => "failed",
    }
}

/// Prints `cmd: what: reason`; the exit code 1.
fn fail(cmd: &str, what: &str, e: Error) -> i64 {
    eprintln!("{cmd}: {what}: {}", message(e));
    1
}

fn usage(text: &str) -> i64 {
    eprintln!("usage: {text}");
    2
}

/// Buffered standard output: whole writes of up to 16 KiB. `false` once the reader is gone
/// (a pipe closed at the other end): the command should stop.
struct Out {
    buf: Vec<u8>,
    ok: bool,
}

impl Out {
    fn new() -> Out {
        Out {
            buf: Vec::with_capacity(16 << 10),
            ok: true,
        }
    }

    fn write(&mut self, data: &[u8]) -> bool {
        if self.buf.len() + data.len() > self.buf.capacity() {
            self.flush();
        }
        if data.len() > self.buf.capacity() {
            self.ok &= libos::write_stdout(data).is_ok();
        } else {
            self.buf.extend_from_slice(data);
        }
        self.ok
    }

    fn line(&mut self, data: &[u8]) -> bool {
        self.write(data) && self.write(b"\n")
    }

    fn flush(&mut self) -> bool {
        if !self.buf.is_empty() {
            self.ok &= libos::write_stdout(&self.buf).is_ok();
            self.buf.clear();
        }
        self.ok
    }
}

/// Calls `f` on each line (without its newline) of the files, or of stdin if there are none.
/// Stops early when `f` returns false. Memory: a 16 KiB buffer plus the longest line.
fn for_each_line(cmd: &str, paths: &[&str], mut f: impl FnMut(&[u8]) -> bool) -> i64 {
    let mut code = 0;
    let mut chunk = alloc::vec![0u8; 16 << 10];
    let mut carry: Vec<u8> = Vec::new();
    let mut run = |read: &mut dyn FnMut(&mut [u8]) -> libos::Result<usize>| -> libos::Result<bool> {
        carry.clear();
        loop {
            let n = read(&mut chunk)?;
            if n == 0 {
                return Ok(carry.is_empty() || f(&carry));
            }
            let mut start = 0;
            for i in 0..n {
                if chunk[i] == b'\n' {
                    let go = if carry.is_empty() {
                        f(&chunk[start..i])
                    } else {
                        carry.extend_from_slice(&chunk[start..i]);
                        let go = f(&carry);
                        carry.clear();
                        go
                    };
                    if !go {
                        return Ok(false);
                    }
                    start = i + 1;
                }
            }
            carry.extend_from_slice(&chunk[start..n]);
        }
    };
    if paths.is_empty() {
        if let Err(e) = run(&mut |b| libos::read_stdin(b)) {
            code = fail(cmd, "stdin", e);
        }
        return code;
    }
    for p in paths {
        let result = libos::fs::File::open(p).and_then(|mut file| run(&mut |b| file.read(b)));
        match result {
            Ok(true) => {}
            Ok(false) => break,
            Err(e) => code = fail(cmd, p, e),
        }
    }
    code
}

/// Splits `-x` flags (single letters, possibly grouped) from the other arguments; `-n N`-style
/// options take the next argument when their letter is in `with_value`.
fn options<'a>(args: &[&'a str], with_value: &str) -> (String, Vec<(char, &'a str)>, Vec<&'a str>) {
    let (mut flags, mut values, mut rest) = (String::new(), Vec::new(), Vec::new());
    let mut it = args.iter();
    while let Some(&a) = it.next() {
        if a.len() > 1 && a.starts_with('-') && !a.starts_with("--") {
            for c in a[1..].chars() {
                if with_value.contains(c) {
                    values.push((c, it.next().copied().unwrap_or("")));
                } else {
                    flags.push(c);
                }
            }
        } else {
            rest.push(a);
        }
    }
    (flags, values, rest)
}

/// Seconds since 1970 to (year, month, day, hour, minute, second), proleptic Gregorian (UTC).
fn civil(secs: u64) -> (u64, u64, u64, u64, u64, u64) {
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
