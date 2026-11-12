//! File commands: ls, cd, pwd, cat, touch, mkdir, rm, mv, cp, df, and `echo > file`.
//! Paths are taken relative to the shell's current directory. earlier moves the commands
//! that are not about the shell itself into programs on the disk.

use alloc::string::String;
use alloc::vec::Vec;

use libos::fs::{self, Kind};
use libos::{Error, eprintln, print, println};

fn message(e: Error) -> &'static str {
    match e {
        Error::NotFound => "no such file or directory",
        Error::Exists => "already exists",
        Error::NotDir => "not a directory",
        Error::IsDir => "is a directory",
        Error::NotEmpty => "directory not empty",
        Error::NoSpace => "disk full",
        Error::TooLarge => "name too long",
        Error::NotPermitted => "not permitted",
        _ => "failed",
    }
}

/// Prints `cmd: path: reason`; the exit code 1.
fn fail(cmd: &str, path: &str, e: Error) -> i64 {
    eprintln!("{cmd}: {path}: {}", message(e));
    1
}

/// Runs a file command; `None` if `cmd` is not one.
pub fn run(cwd: &mut String, cmd: &str, args: &[&str]) -> Option<i64> {
    let abs = |p: &str| cmdline::absolute(cwd, p);
    Some(match cmd {
        "pwd" => {
            println!("{cwd}");
            0
        }
        "cd" => {
            let to = abs(args.first().copied().unwrap_or("/"));
            match fs::metadata(&to) {
                Ok(m) if m.is_dir() => {
                    *cwd = to;
                    0
                }
                Ok(_) => fail("cd", &to, Error::NotDir),
                Err(e) => fail("cd", &to, e),
            }
        }
        "ls" => {
            let long = args.contains(&"-l");
            let paths: Vec<&str> = args.iter().copied().filter(|a| *a != "-l").collect();
            let target = abs(paths.first().copied().unwrap_or("."));
            ls(&target, long)
        }
        "cat" => {
            let mut code = 0;
            for p in args {
                match fs::read(&abs(p)) {
                    Ok(data) => print!("{}", String::from_utf8_lossy(&data)),
                    Err(e) => code = fail("cat", p, e),
                }
            }
            code
        }
        "touch" => each(
            args,
            |p| match fs::metadata(&abs(p)) {
                Ok(_) => Ok(()),
                Err(Error::NotFound) => fs::File::append(&abs(p)).map(drop),
                Err(e) => Err(e),
            },
            "touch",
        ),
        "mkdir" => each(args, |p| fs::create_dir(&abs(p)), "mkdir"),
        "rm" => {
            let recursive = args.contains(&"-r");
            let paths: Vec<&str> = args.iter().copied().filter(|a| *a != "-r").collect();
            each(&paths, |p| remove(&abs(p), recursive), "rm")
        }
        "mv" => match args {
            [from, to] => {
                let to = into_dir(&abs(from), &abs(to));
                fs::rename(&abs(from), &to).map_or_else(|e| fail("mv", from, e), |()| 0)
            }
            _ => usage("mv <from> <to>"),
        },
        "cp" => match args {
            [from, to] => {
                let to = into_dir(&abs(from), &abs(to));
                copy(&abs(from), &to).map_or_else(|e| fail("cp", from, e), |()| 0)
            }
            _ => usage("cp <from> <to>"),
        },
        "sync" => fs::sync().map_or_else(|e| fail("sync", "/", e), |()| 0),
        "df" => match fs::statfs() {
            Ok(s) => {
                println!("{:>12} {:>12} {:>12}  MOUNTED ON", "SIZE", "USED", "FREE");
                println!(
                    "{:>8} KiB {:>8} KiB {:>8} KiB  /",
                    s.total / 1024,
                    (s.total - s.free) / 1024,
                    s.free / 1024
                );
                0
            }
            Err(e) => fail("df", "/", e),
        },
        _ => return None,
    })
}

fn usage(text: &str) -> i64 {
    eprintln!("usage: {text}");
    2
}

fn each(paths: &[&str], mut f: impl FnMut(&str) -> libos::Result<()>, cmd: &str) -> i64 {
    if paths.is_empty() {
        return usage(&alloc::format!("{cmd} <path>..."));
    }
    let mut code = 0;
    for p in paths {
        if let Err(e) = f(p) {
            code = fail(cmd, p, e);
        }
    }
    code
}

/// `to`, or `to/<name of from>` when `to` is a directory (as `mv`/`cp` do).
fn into_dir(from: &str, to: &str) -> String {
    match fs::metadata(to) {
        Ok(m) if m.is_dir() => {
            let name = from.rsplit('/').next().unwrap_or(from);
            cmdline::absolute(to, name)
        }
        _ => String::from(to),
    }
}

fn remove(path: &str, recursive: bool) -> libos::Result<()> {
    let m = fs::metadata(path)?;
    if !m.is_dir() {
        return fs::remove_file(path);
    }
    if !recursive {
        return Err(Error::IsDir);
    }
    for e in fs::read_dir(path)? {
        if e.name != "." && e.name != ".." {
            remove(&cmdline::absolute(path, &e.name), true)?;
        }
    }
    fs::remove_dir(path)
}

fn copy(from: &str, to: &str) -> libos::Result<()> {
    let mut src = fs::File::open(from)?;
    if src.metadata()?.is_dir() {
        return Err(Error::IsDir);
    }
    let mut dst = fs::File::create(to)?;
    let mut buf = alloc::vec![0u8; abi::SHM_FS_SIZE];
    loop {
        let n = src.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        dst.write_all(&buf[..n])?;
    }
}

fn ls(path: &str, long: bool) -> i64 {
    let entries = match fs::metadata(path) {
        Ok(m) if !m.is_dir() => {
            let name = path.rsplit('/').next().unwrap_or(path);
            alloc::vec![fs::DirEntry {
                name: name.into(),
                kind: m.kind,
                size: m.size,
                mtime: m.mtime,
            }]
        }
        Ok(_) => match fs::read_dir(path) {
            Ok(list) => list,
            Err(e) => return fail("ls", path, e),
        },
        Err(e) => return fail("ls", path, e),
    };
    let mut names = Vec::new();
    for e in entries.iter().filter(|e| e.name != "." && e.name != "..") {
        let slash = if e.kind == Kind::Dir { "/" } else { "" };
        if long {
            let (y, mo, d, h, mi, _) = crate::civil(e.mtime);
            let kind = if e.kind == Kind::Dir { 'd' } else { '-' };
            println!(
                "{kind} {:>10}  {y:04}-{mo:02}-{d:02} {h:02}:{mi:02}  {}{slash}",
                e.size, e.name
            );
        } else {
            names.push(alloc::format!("{}{slash}", e.name));
        }
    }
    if !long && !names.is_empty() {
        println!("{}", names.join("  "));
    }
    0
}

/// `echo words > file` and `echo words >> file` (earlier makes redirection general).
/// `None` if the line has no redirection.
pub fn echo_redirect(cwd: &str, args: &[&str]) -> Option<i64> {
    let at = args.iter().position(|a| *a == ">" || *a == ">>")?;
    let Some(file) = args.get(at + 1).filter(|_| args.len() == at + 2) else {
        return Some(usage("echo <words> > <file>"));
    };
    let path = cmdline::absolute(cwd, file);
    let text = alloc::format!("{}\n", args[..at].join(" "));
    let result = if args[at] == ">" {
        fs::write(&path, text.as_bytes())
    } else {
        fs::File::append(&path).and_then(|mut f| f.write_all(text.as_bytes()))
    };
    Some(result.map_or_else(|e| fail("echo", file, e), |()| 0))
}
