//! What a WebAssembly module may reach (ADR-37): paths inside the directories it was
//! given, and its manifest (`app.toml` beside `app.wasm`). No I/O here: host tested.
//! ADR-38: the network a module may use (`net`).
#![no_std]

extern crate alloc;

pub mod module;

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
    pub net: Vec<NetRule>,
    /// Millions of instructions a module may run without input or output (its CPU
    /// limit); 0: no limit.
    pub fuel_millions: Option<u64>,
}

/// One network permission; `None` is `*` (any).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetRule {
    /// `listen tcp PORT`
    Listen(Option<u16>),
    /// `connect tcp HOST:PORT` (a name or an address, as the module gives it)
    Connect(Option<String>, Option<u16>),
}

/// `listen tcp 8080`, `listen tcp *`, `connect tcp example.com:443`, `connect tcp *:443`.
pub fn net_rule(spec: &str) -> Result<NetRule, String> {
    let bad =
        || alloc::format!("{spec}: expected \"listen tcp PORT\" or \"connect tcp HOST:PORT\"");
    let port = |p: &str| match p {
        "*" => Ok(None),
        p => p
            .parse::<u16>()
            .ok()
            .filter(|&p| p > 0)
            .map(Some)
            .ok_or_else(bad),
    };
    let words: Vec<&str> = spec.split_whitespace().collect();
    match words[..] {
        ["listen", "tcp", p] => Ok(NetRule::Listen(port(p)?)),
        ["connect", "tcp", hp] => {
            let (host, p) = hp.rsplit_once(':').ok_or_else(bad)?;
            let host = match host.trim_start_matches('[').trim_end_matches(']') {
                "" => return Err(bad()),
                "*" => None,
                h => Some(h.to_ascii_lowercase()),
            };
            Ok(NetRule::Connect(host, port(p)?))
        }
        _ => Err(bad()),
    }
}

impl Grants {
    pub fn may_listen(&self, port: u16) -> bool {
        self.net
            .iter()
            .any(|r| matches!(r, NetRule::Listen(p) if p.is_none_or(|p| p == port)))
    }

    /// `host` as the module names it (a name is not resolved to match an address rule).
    pub fn may_connect(&self, host: &str, port: u16) -> bool {
        self.net.iter().any(|r| match r {
            NetRule::Connect(h, p) => {
                h.as_ref().is_none_or(|h| h.eq_ignore_ascii_case(host))
                    && p.is_none_or(|p| p == port)
            }
            _ => false,
        })
    }
}

/// The most memory a manifest may ask for, in MiB: a program's heap (`abi::HEAP_MAX`, 1 GiB).
/// Whether it is free is checked when the module starts (ADR-39).
pub const MEMORY_MAX_MIB: u32 = 1024;
/// A module's memory when nothing asks for more (no longer also the most).
pub const MEMORY_DEFAULT_MIB: u32 = 16;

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
/// `env` (a list of `NAME` or `NAME=value`), `memory_mib` (a number), `net` (a list of
/// `net_rule`s), `fuel_millions` (a number). A TOML subset: strings in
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
                    return Err(err("memory_mib is 1..1024"));
                }
                g.memory_mib = Some(mib);
            }
            "fuel_millions" => {
                let n: u64 = value
                    .split('#')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .parse()
                    .map_err(|_| err("fuel_millions is a number (0: no limit)"))?;
                g.fuel_millions = Some(n);
            }
            "net" => {
                for r in list(value).ok_or_else(|| err("net is a list of strings"))? {
                    g.net.push(net_rule(&r).map_err(|e| err(&e))?);
                }
            }
            _ => {
                return Err(err(
                    "unknown key (dirs, env, memory_mib, net, fuel_millions)",
                ));
            }
        }
    }
    Ok(g)
}

/// `["a", "b"]` (a comment may follow); `None` if it is not a one-line list of plain strings.
fn list(value: &str) -> Option<Vec<String>> {
    let inner = value.strip_prefix('[')?;
    // The first `]` outside quotes ends the list (`"[::1]:22"` holds one).
    let mut quoted = false;
    let end = inner.bytes().position(|b| {
        quoted ^= b == b'"';
        b == b']' && !quoted
    })?;
    let (inner, rest) = (&inner[..end], &inner[end + 1..]);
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
            "net = [\"listen udp 53\"]",
            "net = [\"listen tcp 0\"]",
            "net = [\"connect tcp example.com\"]",
            "net = [\"connect tcp :443\"]",
            "colour = 1",
            "dirs = /tmp",
            "dirs = [\"tmp\"]",
            "dirs = [\"/a/../etc:/\"]",
            "env = [\"A-B\"]",
            "memory_mib = 4096",
            "memory_mib = 0",
            "memory_mib = lots",
            "dirs = []\ndirs = []",
            "dirs = [\"/a\"] extra",
            "just text",
        ] {
            assert!(manifest(bad).is_err(), "{bad:?} was accepted");
        }
    }

    #[test]
    fn network_rules() {
        let g = manifest(
            "net = [\"listen tcp 8080\", \"connect tcp *:443\", \"connect tcp Example.com:*\", \"connect tcp [::1]:22\"]",
        )
        .unwrap();
        assert!(g.may_listen(8080) && !g.may_listen(8081));
        assert!(g.may_connect("anything.org", 443) && !g.may_connect("anything.org", 80));
        assert!(g.may_connect("example.COM", 80) && !g.may_connect("example.net", 80));
        assert!(g.may_connect("::1", 22) && !g.may_connect("::1", 23));
        // No rule, no network.
        let none = Grants::default();
        assert!(!none.may_listen(8080) && !none.may_connect("example.com", 443));
        assert_eq!(net_rule("listen tcp *"), Ok(NetRule::Listen(None)));
    }
}
