//! The shell: a prompt with line editing, history and completion; pipelines,
//! redirections, `&&` `||` `;`, environment variables; runs programs from the disk (`PATH`) and
//! waits for them. Console input is raw: the shell edits lines itself (`crates/cmdline`).
//! `init` restarts it whenever it ends. Only commands that change the shell itself are
//! built in; the others are programs (`/bin/core`).
#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use cmdline::{Action, Completion, Decoder, Editor, Then};
use libos::fs::{self, File};
use libos::stdio::{Fd, set_fd};
use libos::{Command, Error, Stdio, eprintln, print, println};

libos::entry!(main);

const BUILTINS: &[(&str, &str)] = &[
    ("help", "list the commands"),
    ("cd", "change directory: cd [path]"),
    ("pwd", "print the current directory"),
    ("export", "set an environment variable: export NAME=value"),
    ("unset", "remove an environment variable: unset NAME"),
    ("history", "show the last 100 commands"),
    ("clear", "clear the screen"),
    (
        "time",
        "run a command and print how long it took: time <command>",
    ),
    ("exit", "leave the shell: back to the login screen"),
    ("logout", "the same as exit"),
];

/// `$?` after a program ended by Ctrl+C or a fault, as in other shells.
const KILLED_STATUS: i64 = 130;
const STARTUP_FILE: &str = "/etc/shrc";

struct Shell {
    editor: Editor,
    /// Exit code of the last command (`$?`).
    status: i64,
    /// The environment given to programs (exported variables).
    env: Vec<(String, String)>,
    metrics: bool,
}

fn flush(out: &mut Vec<u8>) {
    if !out.is_empty() {
        let _ = libos::write_stdout(out);
        out.clear();
    }
}

fn main(args: libos::Args) -> i64 {
    let metrics = args.iter().any(|a| a == "--metrics");
    // `shell -c 'line'` (`ssh host cmd`): runs the line, exits with its status.
    let argv: Vec<&str> = args.iter().collect();
    if let Some(i) = argv.iter().position(|&a| a == "-c") {
        let line = argv[i + 1..].join(" ");
        let env: Vec<(String, String)> = libos::vars()
            .map(|(k, v)| (String::from(k), String::from(v)))
            .collect();
        let mut shell = Shell {
            editor: Editor::new("> ", 1024, 100),
            status: 0,
            env,
            metrics: false,
        };
        shell.run(&line);
        return shell.status;
    }
    if libos::set_raw(true).is_err() {
        eprintln!("shell: no console");
        return 1;
    }
    let mut env: Vec<(String, String)> = libos::vars()
        .map(|(k, v)| (String::from(k), String::from(v)))
        .collect();
    for (k, v) in [("PATH", abi::PATH), ("HOME", "/home")] {
        if !env.iter().any(|(n, _)| n == k) {
            env.push((k.into(), v.into()));
        }
    }
    let mut shell = Shell {
        editor: Editor::new("> ", 1024, 100),
        status: 0,
        env,
        metrics,
    };
    if let Ok(text) = fs::read_to_string(STARTUP_FILE) {
        for line in text.lines() {
            shell.run(line);
        }
    }
    println!("Welcome to seOS. Type 'help' for the list of commands.");
    if metrics {
        // Boot to prompt; test builds only.
        println!("METRIC prompt_us={}", libos::now().as_micros());
    }
    let (mut decoder, mut out) = (Decoder::default(), Vec::new());
    shell.prompt(&mut out);
    flush(&mut out);
    let mut buf = [0u8; 256];
    let mut closed = 0;
    loop {
        let n = match libos::read_stdin(&mut buf) {
            Ok(n) => n,
            // A closed Terminal window stays closed: then the shell ends. A restarted `ui`
            // also ends a read with `Closed`, once, then answers again.
            Err(libos::Error::Closed) if closed < 10 => {
                closed += 1;
                let _ = libos::sleep(core::time::Duration::from_millis(50));
                continue;
            }
            Err(libos::Error::Closed) => return 0,
            Err(_) => continue,
        };
        closed = 0;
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
        self.editor
            .set_prompt(&alloc::format!("{}> ", libos::cwd()));
        self.editor.prompt(out);
    }

    fn var(&self, name: &str) -> Option<String> {
        if name == "?" {
            return Some(self.status.to_string());
        }
        self.env
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
    }

    /// Program names in the `PATH` directories.
    fn programs(&self) -> Vec<String> {
        let path = self.var("PATH").unwrap_or_default();
        let mut names: Vec<String> = path
            .split(':')
            .filter(|d| !d.is_empty())
            .filter_map(|d| fs::read_dir(d).ok())
            .flatten()
            .filter(|e| e.kind == fs::Kind::File)
            .map(|e| e.name)
            .collect();
        names.sort_unstable();
        names.dedup();
        names
    }

    fn complete(&mut self, out: &mut Vec<u8>) {
        let (word, first) = self.editor.word();
        if !first {
            return;
        }
        let programs = self.programs();
        let names = BUILTINS
            .iter()
            .map(|&(n, _)| n)
            .chain(programs.iter().map(String::as_str));
        match cmdline::complete(&word, names) {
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
        if line.trim() == "\x04" {
            return; // Ctrl+D on an empty line
        }
        // `time <command line>`: run it and print the elapsed time.
        if let Some(rest) = line.trim_start().strip_prefix("time ") {
            let start = libos::now();
            self.run(rest);
            let ms = (libos::now() - start).as_micros() as f64 / 1000.0;
            println!("real {ms:.1} ms");
            if self.metrics {
                println!("METRIC time_us={}", (libos::now() - start).as_micros());
            }
            return;
        }
        // Each part is parsed (and its variables expanded) when it runs.
        let mut run_next = true;
        for (part, then) in cmdline::split_list(line) {
            if run_next {
                self.status = match cmdline::parse(part, &|name| self.var(name)) {
                    Ok(list) => match list.first() {
                        Some((pipeline, _)) => self.pipeline(pipeline, then == Then::Background),
                        None => self.status,
                    },
                    Err(e) => {
                        let what = match e {
                            cmdline::ParseError::UnterminatedQuote => "unterminated quote".into(),
                            cmdline::ParseError::MissingFile(op) => {
                                alloc::format!("{op}: missing file")
                            }
                            cmdline::ParseError::MissingCommand(op) => {
                                alloc::format!("{op}: missing command")
                            }
                            cmdline::ParseError::Background => {
                                "& (background) is not supported".into()
                            }
                        };
                        eprintln!("{what}");
                        2
                    }
                };
            }
            run_next = match then {
                Then::Always | Then::Background => true,
                Then::IfOk => self.status == 0,
                Then::IfFailed => self.status != 0,
            };
        }
    }

    /// Runs commands joined by `|`; returns the last one's exit code. `background` (`&`): does
    /// not wait, prints the pids; the programs do not get the console's input.
    fn pipeline(&mut self, cmds: &[cmdline::Command], background: bool) -> i64 {
        let builtin = |c: &cmdline::Command| BUILTINS.iter().any(|&(n, _)| n == c.argv[0]);
        if background && cmds.iter().any(builtin) {
            eprintln!("a built-in cannot run in the background");
            return 2;
        }
        if cmds.len() == 1 && builtin(&cmds[0]) {
            return self.with_redirects(&cmds[0]);
        }
        if let Some(c) = cmds.iter().find(|c| builtin(c)) {
            eprintln!("{}: a built-in cannot be part of a pipeline", c.argv[0]);
            return 2;
        }
        // Every program must exist before any starts.
        for c in cmds {
            if let Err(e) = libos::which(&c.argv[0]) {
                return not_found(&c.argv[0], e);
            }
        }
        let mut keep: Vec<File> = Vec::new(); // our ends: closed once the programs have theirs
        let mut pids = Vec::new();
        let mut next_stdin: Option<File> = None;
        let mut status = 0;
        for (i, c) in cmds.iter().enumerate() {
            let last = i + 1 == cmds.len();
            let mut cmd = Command::new(&c.argv[0]);
            cmd.args(&c.argv[1..])
                .envs(self.env.clone())
                .focus(i == 0 && !background);
            let files = (|| -> libos::Result<Option<File>> {
                if let Some(p) = &c.stdin {
                    let f = File::open(p)?;
                    cmd.stdin(Stdio::Handle(f.handle()));
                    keep.push(f);
                } else if let Some(f) = next_stdin.take() {
                    cmd.stdin(Stdio::Handle(f.handle()));
                    keep.push(f);
                }
                if let Some((p, append)) = &c.stdout {
                    let f = if *append {
                        File::append(p)?
                    } else {
                        File::create(p)?
                    };
                    cmd.stdout(Stdio::Handle(f.handle()));
                    keep.push(f);
                }
                if let Some(p) = &c.stderr {
                    let f = File::create(p)?;
                    cmd.stderr(Stdio::Handle(f.handle()));
                    keep.push(f);
                }
                if !last && c.stdout.is_none() {
                    let (r, w) = fs::pipe()?;
                    cmd.stdout(Stdio::Handle(w.handle()));
                    keep.push(w);
                    return Ok(Some(r));
                }
                Ok(None)
            })();
            match files {
                Ok(r) => next_stdin = r,
                Err(e) => {
                    eprintln!("{}: {}", c.argv[0], message(e));
                    status = 1;
                    break;
                }
            }
            match cmd.spawn() {
                Ok(pid) => pids.push(pid),
                Err(e) => {
                    status = not_found(&c.argv[0], e);
                    break;
                }
            }
        }
        drop(keep);
        drop(next_stdin);
        if background {
            let list: Vec<String> = pids.iter().map(|p| alloc::format!("{p}")).collect();
            println!("[{}]", list.join(" "));
            return status;
        }
        for pid in pids {
            status = match libos::wait(pid) {
                Ok(abi::init::KILLED) => KILLED_STATUS,
                Ok(code) => code,
                Err(_) => 1,
            };
        }
        status
    }

    /// A built-in with its `>`/`>>`/`2>` redirections (its input is the console).
    fn with_redirects(&mut self, c: &cmdline::Command) -> i64 {
        let open = |p: &str, append: bool| {
            if append {
                File::append(p)
            } else {
                File::create(p)
            }
        };
        let mut saved = Vec::new();
        let mut files = Vec::new();
        for (n, target) in [
            (1, c.stdout.as_ref().map(|(p, a)| (p, *a))),
            (2, c.stderr.as_ref().map(|p| (p, false))),
        ] {
            if let Some((p, append)) = target {
                match open(p, append) {
                    Ok(f) => {
                        saved.push((n, set_fd(n, Fd::Fs(f.handle()))));
                        files.push(f);
                    }
                    Err(e) => {
                        for (n, fd) in saved {
                            set_fd(n, fd);
                        }
                        eprintln!("{p}: {}", message(e));
                        return 1;
                    }
                }
            }
        }
        let args: Vec<&str> = c.argv[1..].iter().map(String::as_str).collect();
        let code = self.builtin(&c.argv[0], &args);
        for (n, fd) in saved {
            set_fd(n, fd);
        }
        code
    }

    fn builtin(&mut self, cmd: &str, args: &[&str]) -> i64 {
        match cmd {
            "help" => {
                println!("Built-in commands:");
                for (name, what) in BUILTINS {
                    println!("  {name:<10} {what}");
                }
                println!("Programs in /bin (each takes --help; Ctrl+C stops the one running):");
                for line in self.programs().chunks(8) {
                    println!("  {}", line.join(" "));
                }
                println!("Keys: arrows/Home/End edit, Up/Down history, Tab completes.");
                println!(
                    "Join commands with | ; && ||, end one with & to run it in the background, redirect with > >> < 2>; $? is the last exit code."
                );
                0
            }
            "cd" => {
                let to = libos::absolute(args.first().copied().unwrap_or("/"));
                match fs::metadata(&to) {
                    Ok(m) if m.is_dir() => {
                        libos::set_cwd(&to);
                        0
                    }
                    Ok(_) => fail("cd", &to, Error::NotDir),
                    Err(e) => fail("cd", &to, e),
                }
            }
            "pwd" => {
                println!("{}", libos::cwd());
                0
            }
            "export" => {
                for a in args {
                    match a.split_once('=') {
                        Some((k, v)) if !k.is_empty() => {
                            self.env.retain(|(n, _)| n != k);
                            self.env.push((k.into(), v.into()));
                        }
                        _ => {
                            eprintln!("usage: export NAME=value");
                            return 2;
                        }
                    }
                }
                if args.is_empty() {
                    for (k, v) in &self.env {
                        println!("{k}={v}");
                    }
                }
                0
            }
            "unset" => {
                self.env.retain(|(n, _)| !args.contains(&n.as_str()));
                0
            }
            "history" => {
                for (i, h) in self.editor.history().enumerate() {
                    println!("{:>4}  {h}", i + 1);
                }
                0
            }
            "clear" => {
                print!("\x1b[2J\x1b[H");
                0
            }
            "exit" | "logout" => {
                libos::exit(args.first().and_then(|c| c.parse().ok()).unwrap_or(0))
            }
            _ => 127,
        }
    }
}

fn message(e: Error) -> &'static str {
    match e {
        Error::NotFound => "no such file or directory",
        Error::NotDir => "not a directory",
        Error::IsDir => "is a directory",
        Error::NoSpace => "disk full",
        Error::NotExecutable => "not a valid program",
        Error::NotPermitted => "permission denied",
        Error::Loop => "a symbolic link (not followed)",
        _ => "failed",
    }
}

fn fail(cmd: &str, path: &str, e: Error) -> i64 {
    eprintln!("{cmd}: {path}: {}", message(e));
    1
}

/// `command not found` (127) or `not a valid program` (126), as other shells.
fn not_found(name: &str, e: Error) -> i64 {
    match e {
        Error::NotFound => {
            eprintln!("command not found: {name}");
            127
        }
        Error::NotExecutable => {
            eprintln!("{name}: not a valid program");
            126
        }
        Error::NotPermitted => {
            eprintln!("{name}: permission denied");
            126
        }
        e => {
            eprintln!("{name}: cannot start: {e:?}");
            126
        }
    }
}
