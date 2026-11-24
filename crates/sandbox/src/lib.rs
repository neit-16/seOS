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

/// Why a path could not be followed through its symbolic links (ADR-41).
#[derive(Debug, PartialEq, Eq)]
pub enum Follow<E> {
    /// It would leave the directory it starts from: `..` past it, an absolute path or link
    /// target, a NUL byte.
    Denied,
    /// More than `MAX_LINKS` links on the way: a loop, most likely.
    Loop,
    /// What `read_link` answered.
    Io(E),
}

/// Links followed for one path at most, as Linux's `MAXSYMLINKS`.
pub const MAX_LINKS: usize = 40;

/// `path` below `base`, as `join` takes it, with the symbolic links on the way followed (ADR-41:
/// `fs` follows none; `/bin/wasm` follows them here, inside what a module holds).
/// `read_link(components)` gives the target of the link those components (below the given
/// directory's root) name, `None` if they name none. A target is taken from the link's
/// directory; like a `..`, it never leads above `base`, and an absolute one is refused. The
/// last name is followed only with `follow_last`; trailing `/` and `.` do not count as names.
pub fn follow<E>(
    base: &[String],
    path: &str,
    follow_last: bool,
    mut read_link: impl FnMut(&[String]) -> Result<Option<String>, E>,
) -> Result<Vec<String>, Follow<E>> {
    if path.starts_with('/') || path.contains('\0') {
        return Err(Follow::Denied);
    }
    let named = |p: &String| !matches!(p.as_str(), "" | ".");
    let mut out: Vec<String> = base.to_vec();
    // What is left to walk, the next name last.
    let mut todo: Vec<String> = path.split('/').rev().map(String::from).collect();
    let mut links = 0;
    while let Some(part) = todo.pop() {
        match part.as_str() {
            "" | "." => continue,
            ".." => {
                if out.len() == base.len() {
                    return Err(Follow::Denied);
                }
                out.pop();
                continue;
            }
            _ => out.push(part),
        }
        if !follow_last && !todo.iter().any(named) {
            continue;
        }
        let Some(target) = read_link(&out).map_err(Follow::Io)? else {
            continue;
        };
        links += 1;
        if links > MAX_LINKS {
            return Err(Follow::Loop);
        }
        if target.is_empty() || target.starts_with('/') || target.contains('\0') {
            return Err(Follow::Denied);
        }
        // The link's directory, then its target's names before what was left.
        out.pop();
        todo.extend(target.split('/').rev().map(String::from));
    }
    Ok(out)
}

/// What a module is given: directories (the system's path, and the path the module sees),
/// environment variables (`NAME`: copied from the caller's; `NAME=value`: as written) and its
/// memory limit.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Grants {
    pub dirs: Vec<(String, String)>,
    pub env: Vec<String>,
    pub memory_mib: Option<u32>,
    pub net: Vec<NetRule>,
    /// Millions of instructions a module may run without input or output (its CPU
    /// limit); 0: no limit.
    pub fuel_millions: Option<u64>,
    /// ADR-42: the engine it runs on (`None`: `wasmi`, the default).
    pub engine: Option<Engine>,
}

/// A WebAssembly engine (ADR-42).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    /// `/bin/wasm`: the `wasmi` interpreter.
    Wasmi,
    /// `/bin/aot`: Wasmtime, running the module's signed `.aot` file.
    Aot,
}

/// `wasmi` or `aot` (`run --engine`, `engine =` in a manifest).
pub fn engine(name: &str) -> Result<Engine, String> {
    match name {
        "wasmi" => Ok(Engine::Wasmi),
        "aot" => Ok(Engine::Aot),
        _ => Err(alloc::format!("{name}: the engine is \"wasmi\" or \"aot\"")),
    }
}

/// TCP, or (WASI Preview 2's `wasi:sockets`) UDP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proto {
    Tcp,
    Udp,
}

/// One network permission; `None` is `*` (any).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetRule {
    /// `listen tcp PORT`; `listen udp PORT`: bind it.
    Listen(Proto, Option<u16>),
    /// `connect tcp HOST:PORT` (a name or an address, as the module gives it); `connect udp
    /// HOST:PORT`: send there.
    Connect(Proto, Option<String>, Option<u16>),
}

/// `listen tcp 8080`, `listen tcp *`, `connect tcp example.com:443`, `connect tcp *:443`, and the
/// same with `udp`.
pub fn net_rule(spec: &str) -> Result<NetRule, String> {
    let bad = || {
        alloc::format!("{spec}: expected \"listen tcp|udp PORT\" or \"connect tcp|udp HOST:PORT\"")
    };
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
    let proto = match words.get(1) {
        Some(&"tcp") => Proto::Tcp,
        Some(&"udp") => Proto::Udp,
        _ => return Err(bad()),
    };
    match words[..] {
        ["listen", _, p] => Ok(NetRule::Listen(proto, port(p)?)),
        ["connect", _, hp] => {
            let (host, p) = hp.rsplit_once(':').ok_or_else(bad)?;
            let host = match host.trim_start_matches('[').trim_end_matches(']') {
                "" => return Err(bad()),
                "*" => None,
                h => Some(h.to_ascii_lowercase()),
            };
            Ok(NetRule::Connect(proto, host, port(p)?))
        }
        _ => Err(bad()),
    }
}

impl Grants {
    pub fn may_listen(&self, proto: Proto, port: u16) -> bool {
        self.net.iter().any(
            |r| matches!(r, NetRule::Listen(q, p) if *q == proto && p.is_none_or(|p| p == port)),
        )
    }

    /// `host` as the module names it (a name is not resolved to match an address rule).
    pub fn may_connect(&self, proto: Proto, host: &str, port: u16) -> bool {
        self.net.iter().any(|r| match r {
            NetRule::Connect(q, h, p) => {
                *q == proto
                    && h.as_ref().is_none_or(|h| h.eq_ignore_ascii_case(host))
                    && p.is_none_or(|p| p == port)
            }
            _ => false,
        })
    }

    /// whether a name may be looked up (`wasi:sockets/ip-name-lookup`): a `connect`
    /// rule names it, or any host.
    pub fn may_resolve(&self, name: &str) -> bool {
        self.net.iter().any(|r| match r {
            NetRule::Connect(_, h, _) => h.as_ref().is_none_or(|h| h.eq_ignore_ascii_case(name)),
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
/// `net_rule`s), `fuel_millions` (a number), `engine` (`"wasmi"` or `"aot"`). A TOML subset: strings in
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
            "engine" => {
                let name = value
                    .split('#')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .strip_prefix('"')
                    .and_then(|v| v.strip_suffix('"'))
                    .ok_or_else(|| err("engine is a string: \"wasmi\" or \"aot\""))?;
                g.engine = Some(engine(name).map_err(|e| err(&e))?);
            }
            "net" => {
                for r in list(value).ok_or_else(|| err("net is a list of strings"))? {
                    g.net.push(net_rule(&r).map_err(|e| err(&e))?);
                }
            }
            _ => {
                return Err(err(
                    "unknown key (dirs, env, memory_mib, net, fuel_millions, engine)",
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

    /// A file system of links only, for `follow`: path below the root -> target.
    fn links<'a>(
        map: &'a [(&'a str, &'a str)],
    ) -> impl FnMut(&[String]) -> Result<Option<String>, ()> + 'a {
        move |parts| {
            let p = parts.join("/");
            Ok(map
                .iter()
                .find(|(k, _)| *k == p)
                .map(|(_, t)| t.to_string()))
        }
    }

    #[test]
    fn links_are_followed_inside() {
        let fs = [
            ("l", "d"),
            ("sub/up", "../d"),
            ("sub/self", "."),
            ("chain", "l/f"),
            ("dirl", "sub/"),
        ];
        let f = |base: &[&str], path: &str, last: bool| follow(&v(base), path, last, links(&fs));
        // No link: as `join`.
        assert_eq!(f(&[], "a/./b//c", true), Ok(v(&["a", "b", "c"])));
        assert_eq!(f(&["a"], "b/../x", true), Ok(v(&["a", "x"])));
        // `base` is the floor (a directory descriptor's own directory), unlike `join`'s root.
        assert_eq!(f(&["a"], "../x", true), Err(Follow::Denied));
        // On the way, and last when asked.
        assert_eq!(f(&[], "l/f", false), Ok(v(&["d", "f"])));
        assert_eq!(f(&[], "l", true), Ok(v(&["d"])));
        assert_eq!(f(&[], "l", false), Ok(v(&["l"])));
        // Trailing `/` or `.` do not make it a name on the way: the caller decides.
        assert_eq!(f(&[], "l/", false), Ok(v(&["l"])));
        assert_eq!(f(&[], "l/.", true), Ok(v(&["d"])));
        // A target is taken from the link's directory; `..` after a link is the target's.
        assert_eq!(f(&[], "sub/up/f", true), Ok(v(&["d", "f"])));
        assert_eq!(f(&[], "sub/self/self/up", true), Ok(v(&["d"])));
        assert_eq!(f(&[], "l/..", true), Ok(v(&[])));
        assert_eq!(f(&[], "chain", true), Ok(v(&["d", "f"])));
        assert_eq!(f(&[], "dirl/up", true), Ok(v(&["d"])));
    }

    #[test]
    fn links_never_lead_out() {
        let fs = [
            ("out", "/etc"),
            ("up", "../x"),
            ("a/up", "../../x"),
            ("a/side", "../b"),
            ("loop", "loop"),
            ("ping", "pong"),
            ("pong", "ping"),
            ("a/dot", ".."),
        ];
        let f = |base: &[&str], path: &str| follow(&v(base), path, true, links(&fs));
        assert_eq!(f(&[], "out/users"), Err(Follow::Denied));
        assert_eq!(f(&[], "out"), Err(Follow::Denied));
        assert_eq!(f(&[], "up"), Err(Follow::Denied));
        assert_eq!(f(&[], "a/up"), Err(Follow::Denied));
        assert_eq!(f(&[], "a/dot/a/dot/up"), Err(Follow::Denied));
        // Inside the root but above the directory descriptor it starts from: refused, as `..`.
        assert_eq!(f(&[], "a/side"), Ok(v(&["b"])));
        assert_eq!(f(&["a"], "side"), Err(Follow::Denied));
        assert_eq!(f(&["a"], "dot"), Err(Follow::Denied));
        assert_eq!(f(&[], "loop"), Err(Follow::Loop));
        assert_eq!(f(&[], "ping/x"), Err(Follow::Loop));
        assert_eq!(f(&[], "/etc"), Err(Follow::Denied));
        assert_eq!(f(&[], "a\0b"), Err(Follow::Denied));
        // Not followed last: the link itself, wherever it points.
        assert_eq!(follow(&[], "out", false, links(&fs)), Ok(v(&["out"])));
        // `read_link`'s errors come back as they are.
        let failing = |_: &[String]| Err::<Option<String>, _>(7);
        assert_eq!(follow(&[], "a", true, failing), Err(Follow::Io(7)));
    }

    #[test]
    fn link_chains_up_to_the_limit() {
        let names: Vec<String> = (0..=MAX_LINKS + 1)
            .map(|i| alloc::format!("l{i}"))
            .collect();
        let next = |parts: &[String]| -> Result<Option<String>, ()> {
            let i: usize = parts[0][1..].parse().unwrap();
            Ok((i < MAX_LINKS + 1).then(|| alloc::format!("l{}", i + 1)))
        };
        // From l1, MAX_LINKS links reach the last name; from l0, one more is too many.
        assert_eq!(
            follow(&[], &names[1], true, next),
            Ok(v(&[&names[MAX_LINKS + 1]]))
        );
        assert_eq!(follow(&[], &names[0], true, next), Err(Follow::Loop));
    }

    /// Random links and paths: whatever is followed, the result is names below `base`, and
    /// it is refused only by the rules (`..` past `base`, absolute target, loop).
    #[test]
    fn random_links_never_escape() {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let parts = ["..", ".", "a", "b", "", "l", "m"];
        let path = |next: &mut dyn FnMut() -> u64, n: u64| -> String {
            let k = next() % n;
            (0..k)
                .map(|_| parts[(next() % 7) as usize])
                .collect::<Vec<_>>()
                .join("/")
        };
        for _ in 0..20_000 {
            // Links named `l` and `m` in any directory, to random targets (some absolute).
            let (tl, tm) = (path(&mut next, 5), path(&mut next, 5));
            let tm = if next() % 4 == 0 {
                alloc::format!("/{tm}")
            } else {
                tm
            };
            let read = |p: &[String]| -> Result<Option<String>, ()> {
                Ok(match p.last().map(String::as_str) {
                    Some("l") => Some(tl.clone()),
                    Some("m") => Some(tm.clone()),
                    _ => None,
                })
            };
            let base = v(&["a", "b"][..(next() % 3) as usize]);
            let p = path(&mut next, 8);
            match follow(&base, &p, next() % 2 == 0, read) {
                Ok(out) => {
                    assert!(out.starts_with(&base), "{p:?} left {base:?}: {out:?}");
                    assert!(out.iter().all(|c| !matches!(c.as_str(), "" | "." | "..")));
                }
                Err(Follow::Denied | Follow::Loop) => {}
                Err(Follow::Io(())) => unreachable!(),
            }
        }
    }

    #[test]
    fn manifest_engines() {
        assert_eq!(
            manifest("engine = \"aot\"  # fast").unwrap().engine,
            Some(Engine::Aot)
        );
        assert_eq!(
            manifest("engine = \"wasmi\"").unwrap().engine,
            Some(Engine::Wasmi)
        );
        assert_eq!(manifest("dirs = []").unwrap().engine, None);
        assert!(manifest("engine = aot").is_err());
        assert!(manifest("engine = \"jit\"").is_err());
        assert!(engine("cranelift").is_err());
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
            "net = [\"listen sctp 53\"]",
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
        use Proto::{Tcp, Udp};
        assert!(g.may_listen(Tcp, 8080) && !g.may_listen(Tcp, 8081));
        assert!(g.may_connect(Tcp, "anything.org", 443) && !g.may_connect(Tcp, "anything.org", 80));
        assert!(g.may_connect(Tcp, "example.COM", 80) && !g.may_connect(Tcp, "example.net", 80));
        assert!(g.may_connect(Tcp, "::1", 22) && !g.may_connect(Tcp, "::1", 23));
        // a TCP rule allows no UDP; names may be looked up when a rule names them.
        assert!(!g.may_listen(Udp, 8080) && !g.may_connect(Udp, "example.com", 80));
        assert!(g.may_resolve("anything.org") && g.may_resolve("EXAMPLE.com"));
        let u = manifest("net = [\"listen udp 53\", \"connect udp ntp.org:123\"]").unwrap();
        assert!(u.may_listen(Udp, 53) && !u.may_listen(Tcp, 53));
        assert!(u.may_connect(Udp, "ntp.org", 123) && !u.may_connect(Tcp, "ntp.org", 123));
        assert!(u.may_resolve("ntp.org") && !u.may_resolve("example.com"));
        // No rule, no network.
        let none = Grants::default();
        assert!(!none.may_listen(Tcp, 8080) && !none.may_connect(Tcp, "example.com", 443));
        assert!(!none.may_resolve("example.com"));
        assert_eq!(net_rule("listen tcp *"), Ok(NetRule::Listen(Tcp, None)));
        assert!(net_rule("listen sctp 1").is_err() && net_rule("connect udp nohost").is_err());
    }
}
