//! What a WebAssembly module may reach (ADR-37): paths inside the directories it was
//! given, and its manifest (`app.toml` beside `app.wasm`). No I/O here: host tested.
#![no_std]

extern crate alloc;

use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// A path that would leave the directory it starts from (`..` past its root, an absolute
/// path), or one with a byte no file name may hold.
#[derive(Debug, PartialEq, Eq)]
pub struct Denied;

/// `path`, relative to a directory at `base` (its components below a given directory's root),
/// as components below that root. `.` and empty components go; `..` steps back, but never
/// above the root. Absolute paths are refused: a module names files from a directory it holds.
pub fn join(base: &[String], path: &str) -> Result<Vec<String>, Denied> {
    if path.starts_with('/') || path.contains('\0') {
        return Err(Denied);
    }
    let mut out: Vec<String> = base.to_vec();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                out.pop().ok_or(Denied)?;
            }
            name => out.push(name.to_string()),
        }
    }
    Ok(out)
}

/// What a module is given: directories (the system's path, and the path the module sees),
/// environment variables (`NAME`: copied from the caller's; `NAME=value`: as written) and its
/// memory limit.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Grants {
    pub dirs: Vec<(String, String)>,
    pub env: Vec<String>,
    pub memory_mib: Option<u32>,
}

/// The most memory a manifest may ask for, in MiB (a program's own limit is 16 MiB).
pub const MEMORY_MAX_MIB: u32 = 16;

/// `host[:guest]`: a directory of the system and the path the module sees it at (the same one
/// when `:guest` is left out). Both absolute; no `..` in the system's path.
pub fn dir_grant(spec: &str) -> Result<(String, String), String> {
    let (host, guest) = spec.split_once(':').unwrap_or((spec, spec));
    if !host.starts_with('/') || !guest.starts_with('/') {
        return Err(alloc::format!("{spec}: directories are absolute paths"));
    }
    if host.split('/').any(|p| p == "..") {
        return Err(alloc::format!("{spec}: no .. in a directory given"));
    }
    Ok((host.to_string(), guest.to_string()))
}

/// Reads a manifest: `key = value` lines, `#` comments. Keys: `dirs` (a list of `host[:guest]`),
/// `env` (a list of `NAME` or `NAME=value`), `memory_mib` (a number). A TOML subset: strings in
/// double quotes, lists on one line.
pub fn manifest(text: &str) -> Result<Grants, String> {
    let mut g = Grants::default();
    let mut seen: Vec<&str> = Vec::new();
    for (n, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let err = |what: &str| alloc::format!("line {}: {what}", n + 1);
        let (key, value) = line
            .split_once('=')
            .map(|(k, v)| (k.trim(), v.trim()))
            .ok_or_else(|| err("expected key = value"))?;
        if seen.contains(&key) {
            return Err(err("a key given twice"));
        }
        seen.push(key);
        match key {
            "dirs" => {
                for d in list(value).ok_or_else(|| err("dirs is a list of strings"))? {
                    g.dirs.push(dir_grant(&d).map_err(|e| err(&e))?);
                }
            }
            "env" => {
                for e in list(value).ok_or_else(|| err("env is a list of strings"))? {
                    let name = e.split('=').next().unwrap_or("");
                    if name.is_empty()
                        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    {
                        return Err(err("env: NAME or NAME=value"));
                    }
                    g.env.push(e);
                }
            }
            "memory_mib" => {
                let mib: u32 = value
                    .split('#')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .parse()
                    .map_err(|_| err("memory_mib is a number"))?;
                if !(1..=MEMORY_MAX_MIB).contains(&mib) {
                    return Err(err("memory_mib is 1..16"));
                }
                g.memory_mib = Some(mib);
            }
            _ => return Err(err("unknown key (dirs, env, memory_mib)")),
        }
    }
    Ok(g)
}

/// `["a", "b"]` (a comment may follow); `None` if it is not a one-line list of plain strings.
fn list(value: &str) -> Option<Vec<String>> {
    let inner = value.strip_prefix('[')?;
    let (inner, rest) = inner.split_once(']')?;
    let rest = rest.trim();
    if !(rest.is_empty() || rest.starts_with('#')) {
        return None;
    }
    let mut out = Vec::new();
    for item in inner.split(',') {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        let s = item.strip_prefix('"')?.strip_suffix('"')?;
        if s.contains('"') || s.contains('\\') {
            return None;
        }
        out.push(s.to_string());
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|p| p.to_string()).collect()
    }

    #[test]
    fn paths_stay_inside() {
        assert_eq!(join(&[], "a/b.txt"), Ok(v(&["a", "b.txt"])));
        assert_eq!(join(&v(&["a"]), "./b//c"), Ok(v(&["a", "b", "c"])));
        assert_eq!(join(&v(&["a", "b"]), "../c"), Ok(v(&["a", "c"])));
        assert_eq!(join(&v(&["a"]), ".."), Ok(v(&[])));
        assert_eq!(join(&[], ""), Ok(v(&[])));
    }

    #[test]
    fn escapes_are_refused() {
        assert_eq!(join(&[], ".."), Err(Denied));
        assert_eq!(join(&[], "../../etc/users"), Err(Denied));
        assert_eq!(join(&v(&["a"]), "../../etc/users"), Err(Denied));
        assert_eq!(join(&v(&["a"]), "b/../../.."), Err(Denied));
        assert_eq!(join(&[], "/etc/users"), Err(Denied));
        assert_eq!(join(&[], "a\0b"), Err(Denied));
        // Going down and back up stays inside: only the deepest step back counts.
        assert_eq!(join(&[], "a/../b"), Ok(v(&["b"])));
    }

    /// Random paths: an accepted one has only names left, and a path that steps above the
    /// root at any point is refused.
    #[test]
    fn random_paths_never_escape() {
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let parts = ["..", ".", "a", "bb", ""];
        for _ in 0..100_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let n = (x % 8) as usize;
            let mut y = x;
            let path: Vec<&str> = (0..n)
                .map(|_| {
                    y = y.rotate_left(5) ^ 0x9e37;
                    parts[(y % 5) as usize]
                })
                .collect();
            let path = path.join("/");
            let mut depth: i32 = 0;
            // An absolute path is refused as well: it names no file below the root.
            let mut escapes = path.starts_with('/');
            for p in path.split('/') {
                match p {
                    ".." => {
                        depth -= 1;
                        escapes |= depth < 0;
                    }
                    "" | "." => {}
                    _ => depth += 1,
                }
            }
            match join(&[], &path) {
                Ok(v) => {
                    assert!(!escapes, "{path:?} escaped");
                    assert!(v.iter().all(|c| !matches!(c.as_str(), "" | "." | "..")));
                    assert_eq!(v.len() as i32, depth);
                }
                Err(Denied) => assert!(escapes, "{path:?} refused"),
            }
        }
    }

    #[test]
    fn manifests() {
        let g = manifest(
            "# beat\ndirs = [\"/var/lib/beat:/\", \"/tmp\"]  # where\nenv = [\"HOME\", \"X=1\"]\nmemory_mib = 4\n",
        )
        .unwrap();
        assert_eq!(
            g.dirs,
            [
                ("/var/lib/beat".into(), "/".into()),
                ("/tmp".into(), "/tmp".into())
            ]
        );
        assert_eq!(g.env, v(&["HOME", "X=1"]));
        assert_eq!(g.memory_mib, Some(4));
        assert_eq!(manifest(""), Ok(Grants::default()));
    }

    #[test]
    fn bad_manifests() {
        for bad in [
            "net = true",
            "dirs = /tmp",
            "dirs = [\"tmp\"]",
            "dirs = [\"/a/../etc:/\"]",
            "env = [\"A-B\"]",
            "memory_mib = 64",
            "memory_mib = lots",
            "dirs = []\ndirs = []",
            "dirs = [\"/a\"] extra",
            "just text",
        ] {
            assert!(manifest(bad).is_err(), "{bad:?} was accepted");
        }
    }
}
