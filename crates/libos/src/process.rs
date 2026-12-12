//! Arguments, environment, current directory and starting programs.
//! Programs are files on the disk: `spawn` finds them through `PATH`, follows a `#!` stub (one
//! level, ADR-11), reads the ELF into an `EXEC` buffer `init` maps, and asks `init` to start it
//! (`init` never calls `fs`, so the caller does the reading).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::stdio::{Fd, Global, fd, set_fd};
use crate::{Error, Pid, Result, fs, init, init_shm};

/// The arguments: the first is the program name as it was typed.
#[derive(Clone, Copy)]
pub struct Args {
    bytes: &'static [u8],
}

/// The sections of the `ARGS` page (`abi::ARGS`): arguments, environment, settings.
fn sections(bytes: &'static [u8]) -> [&'static [u8]; 3] {
    let mut out: [&[u8]; 3] = [&[], &[], &[]];
    let sep = [abi::ARGS_SEPARATOR, 0];
    let mut rest = bytes;
    for slot in &mut out {
        match rest.windows(2).position(|w| w == sep) {
            // A separator string starts at the page start or right after a NUL.
            Some(i) if i == 0 || rest[i - 1] == 0 => {
                *slot = &rest[..i];
                rest = &rest[i + 2..];
            }
            _ => {
                *slot = rest;
                break;
            }
        }
    }
    out
}

fn strings(section: &'static [u8]) -> impl Iterator<Item = &'static str> {
    let section = section.strip_suffix(&[0]).unwrap_or(section);
    section
        .split(|&b| b == 0)
        .filter(move |_| !section.is_empty())
        .map(|a| core::str::from_utf8(a).unwrap_or("?"))
}

impl Args {
    pub fn iter(self) -> impl Iterator<Item = &'static str> {
        strings(sections(self.bytes)[0])
    }

    pub fn get(self, i: usize) -> Option<&'static str> {
        self.iter().nth(i)
    }
}

static ENV: Global<&'static [u8]> = Global::new(&[]);
static CWD: Global<Option<String>> = Global::new(None);

/// The environment this program was started with, as `(name, value)`.
pub fn vars() -> impl Iterator<Item = (&'static str, &'static str)> {
    strings(ENV.get()).filter_map(|kv| kv.split_once('='))
}

/// Who this program runs as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ids {
    pub uid: u32,
    pub gid: u32,
    /// The user who started it: differs from `uid` in a privileged program (`sudo`).
    pub real_uid: u32,
}

pub fn ids() -> Ids {
    let v = init().control(abi::init::GETUID, 0).unwrap_or(u64::MAX);
    Ids {
        uid: (v & 0xffff) as u32,
        gid: (v >> 16 & 0xffff) as u32,
        real_uid: (v >> 32 & 0xffff) as u32,
    }
}

/// The value of environment variable `name`.
pub fn var(name: &str) -> Option<&'static str> {
    vars().find(|&(k, _)| k == name).map(|(_, v)| v)
}

/// The current directory (absolute).
pub fn cwd() -> &'static str {
    CWD.get().as_deref().unwrap_or("/")
}

/// Changes the current directory (no check that it exists: see `fs::metadata`).
pub fn set_cwd(path: &str) {
    *CWD.get() = Some(cmdline::absolute(cwd(), path));
}

/// `path` made absolute from the current directory.
pub fn absolute(path: &str) -> String {
    cmdline::absolute(cwd(), path)
}

/// Called before `main`: environment, current directory, standard streams. A stream whose
/// token cannot be redeemed stays on the console.
pub(crate) fn start(bytes: &'static [u8]) -> Args {
    let [_, env, settings] = sections(bytes);
    *ENV.get() = env;
    let mut replaces = false;
    for s in strings(settings) {
        let Some((key, value)) = s.split_once('=') else {
            continue;
        };
        let n = match key {
            "cwd" => {
                *CWD.get() = Some(value.into());
                continue;
            }
            "stdin" => 0,
            "stdout" => 1,
            "stderr" => 2,
            "exec" => {
                replaces = true;
                continue;
            }
            _ => continue,
        };
        if let Some(token) = value.strip_prefix("fs:").and_then(|t| t.parse().ok())
            && let Ok(h) = fs::redeem(token)
        {
            set_fd(n, Fd::Fs(h));
        }
    }
    // Started by `exec`: the program replaced kept the tokens alive until now.
    if replaces {
        let _ = init().control(abi::init::EXEC_DONE, 0);
    }
    Args { bytes }
}

/// Where a started program's standard stream goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stdio {
    /// Wherever this program's stream goes.
    Inherit,
    Console,
    /// A handle of this program to `fs` (`fs::File::handle`): a file or a pipe end.
    Handle(u64),
}

/// A program to start: `Command::new("ls").arg("-l").stdout(Stdio::Handle(h)).spawn()`.
pub struct Command {
    program: String,
    args: Vec<String>,
    env: Option<Vec<(String, String)>>,
    cwd: Option<String>,
    stdio: [Stdio; 3],
    focus: bool,
    ids: (u32, u32),
    tty: u32,
    session: bool,
    daemon: bool,
}

impl Command {
    pub fn new(program: &str) -> Command {
        Command {
            program: program.into(),
            args: Vec::new(),
            env: None,
            cwd: None,
            stdio: [Stdio::Inherit; 3],
            focus: true,
            ids: (u32::MAX, u32::MAX),
            tty: u32::MAX,
            session: false,
            daemon: false,
        }
    }

    /// Runs the program as user `uid` with primary group `gid` (only a root process may: `login`,
    /// `sudo`). Default: this program's.
    pub fn user(&mut self, uid: u32, gid: u32) -> &mut Command {
        self.ids = (uid, gid);
        self
    }

    pub fn arg(&mut self, a: &str) -> &mut Command {
        self.args.push(a.into());
        self
    }

    pub fn args<S: AsRef<str>>(&mut self, args: &[S]) -> &mut Command {
        self.args
            .extend(args.iter().map(|a| String::from(a.as_ref())));
        self
    }

    /// The whole environment of the new program (default: this program's).
    pub fn envs(&mut self, vars: Vec<(String, String)>) -> &mut Command {
        self.env = Some(vars);
        self
    }

    pub fn cwd(&mut self, dir: &str) -> &mut Command {
        self.cwd = Some(absolute(dir));
        self
    }

    pub fn stdin(&mut self, s: Stdio) -> &mut Command {
        self.stdio[0] = s;
        self
    }

    pub fn stdout(&mut self, s: Stdio) -> &mut Command {
        self.stdio[1] = s;
        self
    }

    pub fn stderr(&mut self, s: Stdio) -> &mut Command {
        self.stdio[2] = s;
        self
    }

    /// Whether the program gets the console's input (default: yes).
    /// Runs it on terminal `tty` (a Terminal window's, `gfx::open_terminal`) instead of the
    /// caller's.
    pub fn tty(&mut self, tty: u32) -> &mut Command {
        self.tty = tty;
        self
    }

    /// Starts it as the user's desktop session, the one program `ui` lets take the desktop
    /// (only a root process may: `login`).
    pub fn session(&mut self) -> &mut Command {
        self.session = true;
        self
    }

    /// Starts it as a daemon (`svcd`): it may take the daemons' share of memory and
    /// of the servers' tables (only a root process may ask).
    pub fn daemon(&mut self) -> &mut Command {
        self.daemon = true;
        self
    }

    pub fn focus(&mut self, focus: bool) -> &mut Command {
        self.focus = focus;
        self
    }

    pub fn spawn(&self) -> Result<Pid> {
        self.start(false)
    }

    /// Replaces this program with the command, as Unix's `exec`: same PID, parent,
    /// terminal and console; whoever waits for this program gets the new one's exit code. Returns
    /// only on failure (this program then goes on).
    pub fn exec(&self) -> Error {
        match self.start(true) {
            Err(e) => e,
            Ok(_) => unreachable!("init ends a program that execs"),
        }
    }

    fn start(&self, exec: bool) -> Result<Pid> {
        let env: Vec<(String, String)> = self.env.clone().unwrap_or_else(|| {
            vars()
                .map(|(k, v)| (String::from(k), String::from(v)))
                .collect()
        });
        let path_var = env
            .iter()
            .find(|(k, _)| k == "PATH")
            .map_or(abi::PATH, |(_, v)| v.as_str());
        let path = which_in(&self.program, path_var)?;
        let image = load(&path)?;
        let mut tokens = Vec::new();
        let result = (|| {
            let mut settings = Vec::new();
            settings.push(format!("cwd={}", self.cwd.as_deref().unwrap_or(cwd())));
            if exec {
                settings.push(String::from("exec=1"));
            }
            for (n, name) in ["stdin", "stdout", "stderr"].iter().enumerate() {
                let handle = match (self.stdio[n], fd(n)) {
                    (Stdio::Console, _) | (Stdio::Inherit, Fd::Console) => None,
                    (Stdio::Inherit, Fd::Fs(h)) | (Stdio::Handle(h), _) => Some(h),
                };
                match handle {
                    None => settings.push(format!("{name}=console")),
                    Some(h) => {
                        let token = fs::share(h)?;
                        tokens.push(token);
                        settings.push(format!("{name}=fs:{token}"));
                    }
                }
            }
            let mut text = Vec::new();
            let sep = [abi::ARGS_SEPARATOR as char];
            let sep: String = sep.iter().collect();
            let env_strings: Vec<String> = env.iter().map(|(k, v)| format!("{k}={v}")).collect();
            for s in core::iter::once(&self.program)
                .chain(&self.args)
                .chain(core::iter::once(&sep))
                .chain(&env_strings)
                .chain(core::iter::once(&sep))
                .chain(&settings)
            {
                text.extend_from_slice(s.as_bytes());
                text.push(0);
            }
            let head = core::mem::size_of::<abi::SpawnHeader>();
            let shm = init_shm();
            if head + text.len() > shm.len() {
                return Err(Error::TooLarge);
            }
            let header = abi::SpawnHeader {
                strings: text.len() as u32,
                focus: self.focus as u32,
                uid: self.ids.0,
                gid: self.ids.1,
                tty: self.tty,
                session: self.session as u32,
                daemon: self.daemon as u32,
                exec: exec as u32,
            };
            // SAFETY: plain repr(C) data into the session page, unaligned write.
            unsafe { (shm.as_mut_ptr() as *mut abi::SpawnHeader).write_unaligned(header) };
            shm[head..head + text.len()].copy_from_slice(&text);
            init().call(ipc::Op::Control, abi::init::SPAWN, image as u64, 0)
        })();
        if result.is_err() {
            for t in tokens {
                let _ = fs::drop_token(t);
            }
        }
        result
    }
}

/// Starts `program` (a name looked up in `PATH`, or a path) with `args`, sharing this program's
/// streams, environment and current directory. Returns its PID.
pub fn spawn(program: &str, args: &[&str]) -> Result<Pid> {
    Command::new(program).args(args).spawn()
}

/// The file `program` names: a path (with a `/`), or the first match in `PATH`.
pub fn which(program: &str) -> Result<String> {
    which_in(program, var("PATH").unwrap_or(abi::PATH))
}

fn which_in(program: &str, path: &str) -> Result<String> {
    let is_file = |p: &str| fs::metadata(p).is_ok_and(|m| m.kind == fs::Kind::File);
    if program.contains('/') {
        let p = absolute(program);
        return if is_file(&p) {
            Ok(p)
        } else {
            Err(Error::NotFound)
        };
    }
    path.split(':')
        .filter(|d| !d.is_empty())
        .map(|d| format!("{}/{program}", absolute(d).trim_end_matches('/')))
        .find(|p| is_file(p))
        .ok_or(Error::NotFound)
}

/// Reads the program at `path` into an `EXEC` buffer: follows a `#!<path>` stub once; the
/// result must be an ELF file. Returns its length.
fn load(path: &str) -> Result<usize> {
    let mut head = [0u8; 128];
    let mut f = fs::File::open(path)?;
    // shortcut: any execute bit will do (as for root on other systems), checked here in the
    // caller: whoever can read a program can run its code anyway; fs enforces the read right.
    if f.metadata()?.perm & 0o111 == 0 {
        return Err(Error::NotPermitted);
    }
    let n = f.read(&mut head)?;
    let mut file = String::from(path);
    if head[..n].starts_with(b"#!") {
        let line = head[2..n].split(|&b| b == b'\n').next().unwrap_or(&[]);
        let target = core::str::from_utf8(line)
            .map_err(|_| Error::NotExecutable)?
            .trim();
        file = absolute(target);
    } else if !head[..n].starts_with(b"\x7fELF") {
        return Err(Error::NotExecutable);
    }
    let mut f = fs::File::open(&file)?;
    let size = f.metadata()?.size as usize;
    if !(4..=abi::EXEC_MAX).contains(&size) {
        return Err(Error::NotExecutable);
    }
    init().control(abi::init::EXEC_BUFFER, size as u64)?;
    // SAFETY: init mapped `size` bytes (rounded up to pages) at `exec_at` for this program.
    let buf = unsafe { core::slice::from_raw_parts_mut(abi::exec_at(size) as *mut u8, size) };
    let mut at = 0;
    while at < size {
        let got = f.read(&mut buf[at..])?;
        if got == 0 {
            return Err(Error::NotExecutable);
        }
        at += got;
    }
    // A stub's target must be a program itself, not another stub (one level only).
    if !buf.starts_with(b"\x7fELF") {
        return Err(Error::NotExecutable);
    }
    Ok(size)
}
