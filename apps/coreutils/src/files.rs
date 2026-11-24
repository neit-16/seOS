//! File commands (moved here from the shell): cat, cmp, cp, df, find, ls,
//! mkdir, mv, rm, touch. Relative paths are taken from the current directory.

use alloc::string::String;
use alloc::vec::Vec;

use libos::fs::{self, Kind};
use libos::{Error, println};

use crate::{Out, fail, usage};

pub fn run(cmd: &str, args: &[&str]) -> i64 {
    match cmd {
        "ls" => {
            let (flags, _, paths) = crate::options(args, "");
            let long = flags.contains('l');
            let targets = if paths.is_empty() {
                alloc::vec!["."]
            } else {
                paths
            };
            let mut code = 0;
            for (i, t) in targets.iter().enumerate() {
                if targets.len() > 1 {
                    println!("{}{t}:", if i > 0 { "\n" } else { "" });
                }
                code |= ls(t, long);
            }
            code
        }
        "cat" => cat(args),
        // compare two files (the engines' fuzzing compares outputs on the device).
        "cmp" => match args {
            [a, b] => match (fs::read(a), fs::read(b)) {
                (Ok(x), Ok(y)) => match x.iter().zip(&y).position(|(p, q)| p != q) {
                    Some(at) => {
                        println!("{a} {b} differ: byte {}", at + 1);
                        1
                    }
                    None if x.len() != y.len() => {
                        println!("cmp: EOF on {}", if x.len() < y.len() { a } else { b });
                        1
                    }
                    None => 0,
                },
                (Err(e), _) => fail("cmp", a, e) * 2,
                (_, Err(e)) => fail("cmp", b, e) * 2,
            },
            _ => usage("cmp <file> <file>"),
        },
        // The system log: the rotated file first, then the current one.
        "logs" => {
            let old = "/var/log/system.log.1";
            match fs::metadata(old) {
                Ok(_) => cat(&[old, "/var/log/system.log"]),
                Err(_) => cat(&["/var/log/system.log"]),
            }
        }
        "touch" => each(args, "touch", |p| match fs::metadata(p) {
            Ok(_) => Ok(()),
            Err(Error::NotFound) => fs::File::append(p).map(drop),
            Err(e) => Err(e),
        }),
        "mkdir" => each(args, "mkdir", fs::create_dir),
        "rm" => {
            let (flags, _, paths) = crate::options(args, "");
            let recursive = flags.contains('r');
            each(&paths, "rm", |p| remove(&libos::absolute(p), recursive))
        }
        "mv" => match args {
            [from, to] => {
                let to = into_dir(from, to);
                fs::rename(from, &to).map_or_else(|e| fail("mv", from, e), |()| 0)
            }
            _ => usage("mv <from> <to>"),
        },
        "cp" => match args {
            [from, to] => {
                let to = into_dir(from, to);
                copy(from, &to).map_or_else(|e| fail("cp", from, e), |()| 0)
            }
            _ => usage("cp <from> <to>"),
        },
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
        "find" => find(args),
        _ => 127,
    }
}

fn each(paths: &[&str], cmd: &str, mut f: impl FnMut(&str) -> libos::Result<()>) -> i64 {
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

fn cat(paths: &[&str]) -> i64 {
    let mut out = Out::new();
    let mut buf = alloc::vec![0u8; 16 << 10];
    let mut pump = |read: &mut dyn FnMut(&mut [u8]) -> libos::Result<usize>| -> libos::Result<()> {
        loop {
            let n = read(&mut buf)?;
            if n == 0 || !out.write(&buf[..n]) {
                return Ok(());
            }
        }
    };
    let mut code = 0;
    if paths.is_empty()
        && let Err(e) = pump(&mut |b| libos::read_stdin(b))
    {
        code = fail("cat", "stdin", e);
    }
    for p in paths {
        if let Err(e) = fs::File::open(p).and_then(|mut f| {
            if f.metadata()?.is_dir() {
                return Err(Error::IsDir);
            }
            pump(&mut |b| f.read(b))
        }) {
            code = fail("cat", p, e);
        }
    }
    out.flush();
    if out.ok { code } else { 141 }
}

/// `to`, or `to/<name of from>` when `to` is a directory (as `mv`/`cp` do).
fn into_dir(from: &str, to: &str) -> String {
    match fs::metadata(to) {
        Ok(m) if m.is_dir() => {
            let name = from.rsplit('/').next().unwrap_or(from);
            cmdline::absolute(&libos::absolute(to), name)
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
    let meta = src.metadata()?;
    if meta.is_dir() {
        return Err(Error::IsDir);
    }
    let new = fs::metadata(to).is_err();
    let mut dst = fs::File::create(to)?;
    let mut buf = alloc::vec![0u8; abi::SHM_FS_SIZE];
    loop {
        let n = src.read(&mut buf)?;
        if n == 0 {
            break;
        }
        dst.write_all(&buf[..n])?;
    }
    // A new copy keeps the source's permissions (a copied program stays runnable).
    if new {
        fs::chmod(to, meta.perm & 0o777)?;
    }
    Ok(())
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
                perm: m.perm,
                uid: m.uid,
                gid: m.gid,
                ino: m.ino,
            }]
        }
        Ok(_) => match fs::read_dir(path) {
            Ok(list) => list,
            Err(e) => return fail("ls", path, e),
        },
        Err(e) => return fail("ls", path, e),
    };
    let mut out = Out::new();
    let users = if long {
        Some(crate::users::Users::load())
    } else {
        None
    };
    for e in entries.iter().filter(|e| e.name != "." && e.name != "..") {
        let slash = if e.kind == Kind::Dir { "/" } else { "" };
        let line = if let Some(users) = &users {
            let (y, mo, d, h, mi, _) = crate::civil(e.mtime);
            let kind = match e.kind {
                Kind::Dir => 'd',
                Kind::Symlink => 'l',
                _ => '-',
            };
            alloc::format!(
                "{kind}{} {:<8} {:<8} {:>9}  {y:04}-{mo:02}-{d:02} {h:02}:{mi:02}  {}{slash}",
                crate::users::perm_string(e.perm),
                users.user(e.uid),
                users.group(e.gid),
                e.size,
                e.name
            )
        } else {
            alloc::format!("{}{slash}", e.name)
        };
        if !out.line(line.as_bytes()) {
            break;
        }
    }
    out.flush();
    0
}

/// `find [dir] [-name pattern]`: paths under `dir` whose name matches (`*` and `?` wildcards).
fn find(args: &[&str]) -> i64 {
    let (_, values, rest) = crate::options(args, "");
    let _ = values;
    let mut pattern = None;
    let mut dirs = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        if rest[i] == "-name" {
            pattern = rest.get(i + 1).copied();
            i += 2;
        } else {
            dirs.push(rest[i]);
            i += 1;
        }
    }
    // `-name` is a single-dash word, which `options` takes as flags: look again.
    if pattern.is_none()
        && let Some(k) = args.iter().position(|a| *a == "-name")
    {
        pattern = args.get(k + 1).copied();
        dirs.retain(|d| Some(*d) != pattern);
    }
    let start = dirs.first().copied().unwrap_or(".");
    let mut out = Out::new();
    let root = libos::absolute(start);
    let shown = |p: &str| -> String {
        // Show paths the way they were asked for: relative stays relative.
        if start.starts_with('/') {
            p.into()
        } else {
            alloc::format!(
                "{}{}",
                start.trim_end_matches('/'),
                &p[root.trim_end_matches('/').len()..]
            )
        }
    };
    let mut stack = alloc::vec![root.clone()];
    let mut code = 0;
    while let Some(dir) = stack.pop() {
        let list = match fs::read_dir(&dir) {
            Ok(l) => l,
            Err(e) => {
                code = fail("find", &dir, e);
                continue;
            }
        };
        for e in list.iter().filter(|e| e.name != "." && e.name != "..") {
            let path = cmdline::absolute(&dir, &e.name);
            if pattern.is_none_or(|p| matches(p.as_bytes(), e.name.as_bytes()))
                && !out.line(shown(&path).as_bytes())
            {
                return 141;
            }
            if e.kind == Kind::Dir {
                stack.push(path);
            }
        }
    }
    out.flush();
    code
}

/// Shell-style wildcard match: `*` any run, `?` one byte.
fn matches(p: &[u8], s: &[u8]) -> bool {
    match (p.first(), s.first()) {
        (None, None) => true,
        (Some(b'*'), _) => matches(&p[1..], s) || (!s.is_empty() && matches(p, &s[1..])),
        (Some(b'?'), Some(_)) => matches(&p[1..], &s[1..]),
        (Some(a), Some(b)) if a == b => matches(&p[1..], &s[1..]),
        _ => false,
    }
}
