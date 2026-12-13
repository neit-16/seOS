//! WASI Preview 1 checked by the official `wasi-testsuite`, and
//! real applications built for `wasm32-wasip1` without changing their sources.
//!
//! - `cargo xtask wasi-vendor <clone>`: copies the prebuilt Preview 1 tests of a
//!   `wasi-testsuite` clone (branch `prod/testsuite-base`) into `tests/wasi-testsuite`, without
//!   their custom sections (debug information and names: 104 MB down to 4.4 MB; the code is
//!   byte for byte the same).
//! - Test images carry them in `/usr/local/share/wasm-tests` (not release images, and not counted in
//!   `system_disk_bytes`): `suite` runs every test over SSH as the official runner does with
//!   wasmtime (`--dir <root>::/`, `--env`, arguments; exit code and stdout compared).
//! - `cargo xtask wasi-test`: boots the headless build and runs only these.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::{
    HEADLESS, Ordering, Platform, Result, Step, boot, build, disk_image, qemu_disk, root, sh,
    ssh_authorize_step, ssh_run,
};

/// Where test images keep what only tests use.
pub const GUEST_DIR: &str = "/usr/local/share/wasm-tests";
/// The suites (directories of `tests/wasi-testsuite`), as upstream names them.
const SUITES: &[&str] = &["rust", "c", "assemblyscript"];
/// The upstream commit vendored (branch `prod/testsuite-base`).
pub const UPSTREAM: &str = "de056c60895ff589996da758c91200cda41feebe";

/// Tests that fail by design, with the reason (the maintainer approves this list:).
/// Empty since ADR-41: the 7 link tests pass, links followed inside what a
/// module is given only.
pub const EXCEPTIONS: &[(&str, &str)] = &[];

/// ADR-41: the tests of links, run once more in `/tmp` (the RAM file system keeps its own).
const LINK_TESTS: &[&str] = &[
    "rust/dangling_symlink",
    "rust/nofollow_errors",
    "rust/path_exists",
    "rust/path_link",
    "rust/path_symlink_trailing_slashes",
    "rust/readlink",
    "rust/symlink_create",
    "rust/symlink_filestat",
    "rust/symlink_loop",
];

/// A WebAssembly module without its custom sections (id 0): names and debug information.
pub fn strip_custom(data: &[u8]) -> Result<Vec<u8>> {
    if !data.starts_with(b"\0asm") || data.len() < 8 {
        return Err("not a WebAssembly module".into());
    }
    let mut out = data[..8].to_vec();
    let mut at = 8;
    while at < data.len() {
        let id = data[at];
        let (mut size, mut shift, mut i) = (0usize, 0, at + 1);
        loop {
            let b = *data.get(i).ok_or("cut section header")?;
            i += 1;
            size |= ((b & 0x7f) as usize) << shift;
            shift += 7;
            if b < 0x80 {
                break;
            }
            if shift > 35 {
                return Err("bad section size".into());
            }
        }
        let end = i
            .checked_add(size)
            .filter(|&e| e <= data.len())
            .ok_or("cut section")?;
        if id != 0 {
            out.extend_from_slice(&data[at..end]);
        }
        at = end;
    }
    Ok(out)
}

fn copy_tree(from: &Path, to: &Path) -> Result {
    fs::create_dir_all(to).map_err(|e| format!("{}: {e}", to.display()))?;
    for e in fs::read_dir(from).map_err(|e| format!("{}: {e}", from.display()))? {
        let e = e.map_err(|e| e.to_string())?;
        let (src, dst) = (e.path(), to.join(e.file_name()));
        if e.file_type().map_err(|e| e.to_string())?.is_dir() {
            copy_tree(&src, &dst)?;
        } else {
            fs::copy(&src, &dst).map_err(|e| format!("{}: {e}", src.display()))?;
        }
    }
    Ok(())
}

/// `cargo xtask wasi-vendor <clone>`.
pub fn vendor(src: &Path) -> Result {
    let dest = root().join("tests/wasi-testsuite");
    let _ = fs::remove_dir_all(&dest);
    let (mut n, mut before, mut after) = (0, 0, 0);
    for suite in SUITES {
        let from = src.join(format!("tests/{suite}/testsuite/wasm32-wasip1"));
        let to = dest.join(suite);
        fs::create_dir_all(&to).map_err(|e| e.to_string())?;
        for e in fs::read_dir(&from).map_err(|e| format!("{}: {e}", from.display()))? {
            let p = e.map_err(|e| e.to_string())?.path();
            let name = p.file_name().unwrap().to_owned();
            if p.is_dir() {
                copy_tree(&p, &to.join(&name))?;
            } else if p.extension().is_some_and(|x| x == "wasm") {
                let data = fs::read(&p).map_err(|e| e.to_string())?;
                let stripped = strip_custom(&data).map_err(|e| format!("{}: {e}", p.display()))?;
                (before, after, n) = (before + data.len(), after + stripped.len(), n + 1);
                fs::write(to.join(&name), stripped).map_err(|e| e.to_string())?;
            } else if p.extension().is_some_and(|x| x == "json") {
                fs::copy(&p, to.join(&name)).map_err(|e| e.to_string())?;
            }
        }
    }
    fs::copy(src.join("LICENSE"), dest.join("LICENSE")).map_err(|e| e.to_string())?;
    let commit = Command::new("git")
        .args(["-C"])
        .arg(src)
        .args(["rev-parse", "HEAD"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    fs::write(
        dest.join("README.md"),
        format!(
            "# wasi-testsuite (vendored)\n\n\
             The official WASI test suite's prebuilt Preview 1 tests (Rust, C, AssemblyScript), from\n\
             <https://github.com/WebAssembly/wasi-testsuite>, branch `prod/testsuite-base`, commit\n\
             `{commit}`. Apache-2.0 (`LICENSE`).\n\n\
             Copied by `cargo xtask wasi-vendor <clone>`: the `.wasm` files lost their custom\n\
             sections (debug information and names), nothing else. Run on seOS by `cargo xtask\n\
             wasi-test` and by `cargo xtask test`; the tests that fail by design are listed, with\n\
             the reason, in `xtask/src/wasi.rs` (`EXCEPTIONS`) and `docs/user-guide/wasm.md`.\n"
        ),
    )
    .map_err(|e| e.to_string())?;
    println!(
        "wasi-vendor: {n} tests, {} KiB (was {} KiB with custom sections), commit {commit}",
        after >> 10,
        before >> 10
    );
    if commit != UPSTREAM {
        println!("wasi-vendor: update UPSTREAM in xtask/src/wasi.rs to {commit}");
    }
    Ok(())
}

/// Functions of `many.wasm`: more than wasmi's old fixed limit (10,000), within what the
/// default 16 MiB allows (64,000).
pub const MANY_FUNCTIONS: u32 = 60_000;

fn leb(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

/// A module of `n` functions: `_start` (the first) calls the last, which calls
/// `proc_exit(7)`; the others are 44 bytes of `nop`s.
pub fn many_functions(n: u32) -> Vec<u8> {
    let section = |id: u8, body: Vec<u8>, m: &mut Vec<u8>| {
        m.push(id);
        leb(body.len() as u64, m);
        m.extend(body);
    };
    let mut m = b"\0asm\x01\0\0\0".to_vec();
    // Types: () -> (), (i32) -> ().
    section(1, vec![2, 0x60, 0, 0, 0x60, 1, 0x7f, 0], &mut m);
    let mut imports = vec![1];
    for name in ["wasi_snapshot_preview1", "proc_exit"] {
        leb(name.len() as u64, &mut imports);
        imports.extend(name.as_bytes());
    }
    imports.extend([0x00, 1]);
    section(2, imports, &mut m);
    let mut funcs = Vec::new();
    leb(n as u64, &mut funcs);
    funcs.extend(std::iter::repeat_n(0u8, n as usize));
    section(3, funcs, &mut m);
    section(5, vec![1, 0, 1], &mut m);
    let mut exports = vec![2];
    for (name, kind, index) in [("_start", 0u8, 1u64), ("memory", 2, 0)] {
        leb(name.len() as u64, &mut exports);
        exports.extend(name.as_bytes());
        exports.push(kind);
        leb(index, &mut exports);
    }
    section(7, exports, &mut m);
    let mut code = Vec::new();
    leb(n as u64, &mut code);
    for i in 1..=n {
        let mut body = vec![0u8]; // no locals
        if i == 1 {
            body.push(0x10); // call the last
            leb(n as u64, &mut body);
        } else if i == n {
            body.extend([0x41, 7, 0x10, 0]); // i32.const 7; call proc_exit
        }
        body.resize(43, 0x01); // nop
        body.push(0x0b);
        leb(body.len() as u64, &mut code);
        code.extend(body);
    }
    section(10, code, &mut m);
    m
}

/// Copies the suite (and the applications, once built) into a test image's tree.
pub fn install(tree: &Path) -> Result {
    let to = tree.join(GUEST_DIR.trim_start_matches('/'));
    let _ = fs::remove_dir_all(&to);
    copy_tree(
        &root().join("tests/wasi-testsuite"),
        &to.join("wasi-testsuite"),
    )?;
    fs::write(to.join("many.wasm"), many_functions(MANY_FUNCTIONS)).map_err(|e| e.to_string())?;
    // ADR-43: the Rust tests again, as WASI 0.2 components (tests/wasi-testsuite-p2),
    // in rust/p2 beside the modules: the same expectations and fixtures.
    let src = root().join("tests/wasi-testsuite-p2");
    sh(super::cargo()
        .args([
            "build",
            "-q",
            "--release",
            "--target",
            "wasm32-wasip2",
            "--manifest-path",
        ])
        .arg(src.join("Cargo.toml")))?;
    let p2 = to.join("wasi-testsuite/rust/p2");
    fs::create_dir_all(&p2).map_err(|e| e.to_string())?;
    for c in cases()?.iter().filter(|c| c.id.starts_with("rust/")) {
        let name = c.id.split_once('/').unwrap().1;
        let built = src.join(format!("target/wasm32-wasip2/release/{name}.wasm"));
        fs::copy(&built, p2.join(format!("{name}.wasm")))
            .map_err(|e| format!("{}: {e}", built.display()))?;
    }
    // modules wasmi 2.0.2 got wrong (vendor/wasmi_ir), checked on both engines.
    copy_tree(&root().join("tests/wasm/wat"), &to.join("regress"))?;
    build_apps()?;
    let dest = to.join("apps");
    fs::create_dir_all(&dest).map_err(|e| e.to_string())?;
    for f in APPS
        .iter()
        .map(|a| format!("{}.wasm", a.name))
        .chain(["files.js".into()])
    {
        fs::copy(apps_dir().join(&f), dest.join(&f)).map_err(|e| format!("{f}: {e}"))?;
    }
    // `fuzz-engines`' batch of modules, if one is being run.
    let batch = super::fuzzeng::BATCH.lock().unwrap().clone();
    if !batch.is_empty() {
        let d = to.join("fuzz");
        fs::create_dir_all(&d).map_err(|e| e.to_string())?;
        for (i, (_, m)) in batch.iter().enumerate() {
            fs::write(d.join(format!("m{i}.wasm")), m).map_err(|e| e.to_string())?;
        }
    }
    // ADR-42: each also compiled for /bin/aot and signed (the tests run both engines).
    super::aotc::sign_tree(&to, &super::aotc::dev_key()?)
}

// ---- a little JSON: what the tests' `.json` files hold ----

#[derive(Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(fields) => fields.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    fn str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }
}

pub fn parse_json(text: &str) -> Result<Json> {
    let mut p = Parser {
        s: text.as_bytes(),
        at: 0,
    };
    let v = p.value()?;
    p.ws();
    if p.at != p.s.len() {
        return Err(format!("JSON: trailing text at {}", p.at));
    }
    Ok(v)
}

struct Parser<'a> {
    s: &'a [u8],
    at: usize,
}

impl Parser<'_> {
    fn ws(&mut self) {
        while self.s.get(self.at).is_some_and(|c| c.is_ascii_whitespace()) {
            self.at += 1;
        }
    }
    fn eat(&mut self, c: u8) -> Result {
        self.ws();
        if self.s.get(self.at) == Some(&c) {
            self.at += 1;
            Ok(())
        } else {
            Err(format!("JSON: expected {:?} at {}", c as char, self.at))
        }
    }
    fn value(&mut self) -> Result<Json> {
        self.ws();
        match self.s.get(self.at) {
            Some(b'{') => {
                self.at += 1;
                let mut fields = Vec::new();
                self.ws();
                if self.s.get(self.at) == Some(&b'}') {
                    self.at += 1;
                    return Ok(Json::Obj(fields));
                }
                loop {
                    self.ws();
                    let Json::Str(k) = self.value()? else {
                        return Err(format!("JSON: key expected at {}", self.at));
                    };
                    self.eat(b':')?;
                    fields.push((k, self.value()?));
                    self.ws();
                    match self.s.get(self.at) {
                        Some(b',') => self.at += 1,
                        Some(b'}') => {
                            self.at += 1;
                            return Ok(Json::Obj(fields));
                        }
                        _ => return Err(format!("JSON: , or }} expected at {}", self.at)),
                    }
                }
            }
            Some(b'[') => {
                self.at += 1;
                let mut items = Vec::new();
                self.ws();
                if self.s.get(self.at) == Some(&b']') {
                    self.at += 1;
                    return Ok(Json::Arr(items));
                }
                loop {
                    items.push(self.value()?);
                    self.ws();
                    match self.s.get(self.at) {
                        Some(b',') => self.at += 1,
                        Some(b']') => {
                            self.at += 1;
                            return Ok(Json::Arr(items));
                        }
                        _ => return Err(format!("JSON: , or ] expected at {}", self.at)),
                    }
                }
            }
            Some(b'"') => {
                self.at += 1;
                let mut out = String::new();
                loop {
                    let c = *self.s.get(self.at).ok_or("JSON: open string")?;
                    self.at += 1;
                    match c {
                        b'"' => return Ok(Json::Str(out)),
                        b'\\' => {
                            let e = *self.s.get(self.at).ok_or("JSON: open string")?;
                            self.at += 1;
                            out.push(match e {
                                b'n' => '\n',
                                b't' => '\t',
                                b'r' => '\r',
                                b'b' => '\u{8}',
                                b'f' => '\u{c}',
                                b'u' => {
                                    let hex =
                                        self.s.get(self.at..self.at + 4).ok_or("JSON: \\u")?;
                                    self.at += 4;
                                    let code = u32::from_str_radix(
                                        std::str::from_utf8(hex).map_err(|e| e.to_string())?,
                                        16,
                                    )
                                    .map_err(|e| e.to_string())?;
                                    char::from_u32(code).unwrap_or('\u{fffd}')
                                }
                                other => other as char,
                            });
                        }
                        _ => {
                            // UTF-8 passes through byte by byte: collect the whole sequence.
                            let start = self.at - 1;
                            let len = match c {
                                0xf0.. => 4,
                                0xe0.. => 3,
                                0xc0.. => 2,
                                _ => 1,
                            };
                            self.at = start + len;
                            out.push_str(
                                std::str::from_utf8(self.s.get(start..self.at).ok_or("JSON: cut")?)
                                    .map_err(|e| e.to_string())?,
                            );
                        }
                    }
                }
            }
            Some(b't') if self.s[self.at..].starts_with(b"true") => {
                self.at += 4;
                Ok(Json::Bool(true))
            }
            Some(b'f') if self.s[self.at..].starts_with(b"false") => {
                self.at += 5;
                Ok(Json::Bool(false))
            }
            Some(b'n') if self.s[self.at..].starts_with(b"null") => {
                self.at += 4;
                Ok(Json::Null)
            }
            Some(_) => {
                let start = self.at;
                while self
                    .s
                    .get(self.at)
                    .is_some_and(|c| c.is_ascii_digit() || b"+-.eE".contains(c))
                {
                    self.at += 1;
                }
                std::str::from_utf8(&self.s[start..self.at])
                    .ok()
                    .and_then(|t| t.parse().ok())
                    .map(Json::Num)
                    .ok_or_else(|| format!("JSON: value expected at {start}"))
            }
            None => Err("JSON: value expected at the end".into()),
        }
    }
}

// ---- running the suite ----

/// One test, as the official runner reads its `.json` (the legacy keys: args, env, root,
/// exit_code, stdout).
#[derive(Debug, PartialEq)]
pub struct Case {
    /// `suite/name`.
    pub id: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub root: Option<String>,
    pub exit_code: i64,
    pub stdout: Option<String>,
}

pub fn case(suite: &str, name: &str, json: Option<&str>) -> Result<Case> {
    let mut c = Case {
        id: format!("{suite}/{name}"),
        args: Vec::new(),
        env: Vec::new(),
        root: None,
        exit_code: 0,
        stdout: None,
    };
    let Some(text) = json else {
        return Ok(c);
    };
    let j = parse_json(text).map_err(|e| format!("{suite}/{name}.json: {e}"))?;
    if let Some(Json::Arr(a)) = j.get("args") {
        c.args = a.iter().filter_map(|v| v.str().map(String::from)).collect();
    }
    if let Some(Json::Obj(o)) = j.get("env") {
        c.env = o
            .iter()
            .filter_map(|(k, v)| Some((k.clone(), v.str()?.to_string())))
            .collect();
    }
    c.root = j.get("root").and_then(Json::str).map(String::from);
    if let Some(Json::Num(n)) = j.get("exit_code") {
        c.exit_code = *n as i64;
    }
    c.stdout = j.get("stdout").and_then(Json::str).map(String::from);
    Ok(c)
}

/// Every vendored test, in name order.
pub fn cases() -> Result<Vec<Case>> {
    let mut out = Vec::new();
    for suite in SUITES {
        let dir = root().join("tests/wasi-testsuite").join(suite);
        let mut names: Vec<String> = fs::read_dir(&dir)
            .map_err(|e| format!("{}: {e} (cargo xtask wasi-vendor)", dir.display()))?
            .filter_map(|e| {
                let p = e.ok()?.path();
                (p.extension()? == "wasm").then(|| p.file_stem()?.to_str().map(String::from))?
            })
            .collect();
        names.sort();
        for name in names {
            let json = fs::read_to_string(dir.join(format!("{name}.json"))).ok();
            out.push(case(suite, &name, json.as_deref())?);
        }
    }
    Ok(out)
}

/// A word for seOS's shell, as it is: single quotes, and `'\''` for one inside.
pub fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The command that runs `c` on seOS: its stdout, then `@@exit=<code>`. stderr goes to a file
/// (shown when the test fails). Every test gets 16 MiB (the default; naming it keeps the
/// caller's environment out, as wasmtime does) and no environment but its own.
pub fn command(c: &Case) -> String {
    let (suite, name) = c.id.split_once('/').unwrap();
    let base = format!("{GUEST_DIR}/wasi-testsuite/{suite}");
    let mut cmd = format!("{} --memory 16", super::run_cmd());
    if let Some(r) = &c.root {
        cmd += &format!(" --dir {}", quote(&format!("{base}/{r}:/")));
    }
    for (k, v) in &c.env {
        cmd += &format!(" --env {}", quote(&format!("{k}={v}")));
    }
    cmd += &format!(" {base}/{name}.wasm");
    for a in &c.args {
        cmd += &format!(" {}", quote(a));
    }
    cmd + " 2>/tmp/wts.err; echo @@exit=$?"
}

/// ADR-43: the suite's Rust tests as WASI 0.2 components (`rust/p2`), with the same
/// expectations: the pass rate is printed, not a gate (the suite has no Preview 2 set of its own).
pub fn suite_p2() -> Result {
    let cases: Vec<Case> = cases()?
        .into_iter()
        .filter(|c| c.id.starts_with("rust/"))
        .collect();
    reset_fixtures(&cases)?;
    let (mut passed, mut failed) = (0, Vec::new());
    for c in &cases {
        let name = c.id.split_once('/').unwrap().1;
        let cmd = command(c).replace(
            &format!("/rust/{name}.wasm"),
            &format!("/rust/p2/{name}.wasm"),
        );
        let (_, out) = ssh_run(&["root@127.0.0.1", &cmd], &[], None)?;
        match judge(c, &out) {
            Ok(()) => passed += 1,
            Err(why) => {
                let (_, err) = ssh_run(&["root@127.0.0.1", "cat /tmp/wts.err"], &[], None)?;
                let err: String = err.lines().take(4).collect::<Vec<_>>().join(" | ");
                println!("wasi-testsuite P2: fail {}: {why}; stderr: {err}", c.id);
                failed.push(name.to_string());
            }
        }
    }
    println!(
        "wasi-testsuite P2 (Rust tests as components): {passed} of {} passed{}",
        cases.len(),
        if failed.is_empty() {
            String::new()
        } else {
            format!("; failed: {}", failed.join(", "))
        }
    );
    Ok(())
}

/// Whether the output of `command(c)` is what `c` wants: its exit code, and its stdout if it
/// names one. `Err` says what differs.
pub fn judge(c: &Case, out: &str) -> std::result::Result<(), String> {
    let out = out.replace("\r\n", "\n");
    let Some(at) = out.rfind("@@exit=") else {
        return Err(format!("no exit code in {out:?}"));
    };
    let code: i64 = out[at + 7..]
        .split_whitespace()
        .next()
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| format!("bad exit code in {out:?}"))?;
    if code != c.exit_code {
        return Err(format!("exit code {code}, wanted {}", c.exit_code));
    }
    if let Some(want) = &c.stdout
        && &out[..at] != want
    {
        return Err(format!("stdout {:?}, wanted {want:?}", &out[..at]));
    }
    Ok(())
}

/// Removes from the tests' directories on the machine what the vendored copy does not hold.
fn reset_fixtures(cases: &[Case]) -> Result {
    let mut dirs: Vec<(&str, &str)> = cases
        .iter()
        .filter_map(|c| Some((c.id.split_once('/')?.0, c.root.as_deref()?)))
        .collect();
    dirs.sort_unstable();
    dirs.dedup();
    for (suite, r) in dirs {
        let host = root().join("tests/wasi-testsuite").join(suite).join(r);
        let keep: Vec<String> = fs::read_dir(&host)
            .map_err(|e| format!("{}: {e}", host.display()))?
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        let dir = format!("{GUEST_DIR}/wasi-testsuite/{suite}/{r}");
        let (code, out) = ssh_run(&["root@127.0.0.1", &format!("ls {dir}")], &[], None)?;
        if code != 0 {
            return Err(format!("{dir}: {out:?}"));
        }
        let extra: Vec<String> = out
            .split_whitespace()
            // `ls` marks directories with a slash.
            .map(|n| n.trim_end_matches('/'))
            .filter(|n| !keep.iter().any(|k| k == n) && !n.ends_with(".aot"))
            .map(|n| quote(&format!("{dir}/{n}")))
            .collect();
        if !extra.is_empty() {
            ssh_run(
                &["root@127.0.0.1", &format!("rm -r {}", extra.join(" "))],
                &[],
                None,
            )?;
        }
    }
    Ok(())
}

/// Runs the whole suite on the machine booted (SSH as root with the test key). Fails if a test
/// outside `EXCEPTIONS` fails; says so if an exception passes.
pub fn suite() -> Result {
    // `WASI_ONLY=part`: only the tests whose id holds `part`, with all their output.
    let only = std::env::var("WASI_ONLY").ok();
    let cases: Vec<Case> = cases()?
        .into_iter()
        .filter(|c| only.as_ref().is_none_or(|o| c.id.contains(o.as_str())))
        .collect();
    // Some tests leave files in the directory they are given (`dangling_fd`: the official
    // runner gives each a fresh copy). the suite runs once per engine, so what the
    // vendored suite does not have goes first.
    reset_fixtures(&cases)?;
    let (mut passed, mut failed, mut expected, mut surprises) = (0, Vec::new(), 0, Vec::new());
    let start = std::time::Instant::now();
    for c in &cases {
        let (_, out) = ssh_run(&["root@127.0.0.1", &command(c)], &[], None)?;
        if only.is_some() {
            let (_, err) = ssh_run(
                &[
                    "root@127.0.0.1",
                    "cat /tmp/wts.err; free; tail -5 /var/log/services",
                ],
                &[],
                None,
            )?;
            println!("--- {} ---\n{}\n{err}", c.id, command(c));
            println!("{out}");
        }
        let exception = EXCEPTIONS.iter().find(|(id, _)| *id == c.id);
        match (judge(c, &out), exception) {
            (Ok(()), None) => passed += 1,
            (Ok(()), Some(_)) => surprises.push(c.id.clone()),
            (Err(_), Some((_, reason))) => {
                expected += 1;
                // The test's own words (its panic message), beside the reason it is listed.
                let (_, err) = ssh_run(&["root@127.0.0.1", "cat /tmp/wts.err"], &[], None)?;
                let said = err
                    .lines()
                    .skip_while(|l| !l.contains("panicked at"))
                    .nth(1)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                println!(
                    "wasi-testsuite: expected failure {}: {said} ({reason})",
                    c.id
                );
            }
            (Err(why), None) => {
                let (_, err) = ssh_run(&["root@127.0.0.1", "cat /tmp/wts.err"], &[], None)?;
                let err: String = err.lines().take(6).collect::<Vec<_>>().join(" | ");
                println!("wasi-testsuite: FAIL {}: {why}; stderr: {err}", c.id);
                failed.push(c.id.clone());
            }
        }
    }
    // ADR-41: the link tests again, in a directory of `/tmp`.
    let in_tmp: Vec<&Case> = cases
        .iter()
        .filter(|c| LINK_TESTS.contains(&c.id.as_str()))
        .collect();
    if !in_tmp.is_empty() {
        ssh_run(
            &[
                "root@127.0.0.1",
                "rm -r /tmp/wts-links; mkdir /tmp/wts-links",
            ],
            &[],
            None,
        )?;
    }
    for c in &in_tmp {
        let name = c.id.split_once('/').unwrap().1;
        let cmd = format!(
            "{} --memory 16 --dir /tmp/wts-links:/ {GUEST_DIR}/wasi-testsuite/rust/{name}.wasm \
             2>/tmp/wts.err; echo @@exit=$?",
            super::run_cmd()
        );
        let (_, out) = ssh_run(&["root@127.0.0.1", &cmd], &[], None)?;
        match judge(c, &out) {
            Ok(()) => passed += 1,
            Err(why) => {
                let (_, err) = ssh_run(&["root@127.0.0.1", "cat /tmp/wts.err"], &[], None)?;
                let err: String = err.lines().take(6).collect::<Vec<_>>().join(" | ");
                println!(
                    "wasi-testsuite: FAIL {} in /tmp: {why}; stderr: {err}",
                    c.id
                );
                failed.push(format!("{} (in /tmp)", c.id));
            }
        }
    }
    println!(
        "wasi-testsuite ({}): {passed} passed, {} failed, {expected} expected failures (EXCEPTIONS), {} tests ({} in /tmp) in {:.0} s",
        super::engine_label(),
        failed.len(),
        cases.len() + in_tmp.len(),
        in_tmp.len(),
        start.elapsed().as_secs_f64()
    );
    if !surprises.is_empty() {
        println!(
            "wasi-testsuite: these exceptions pass now (take them off the list): {surprises:?}"
        );
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "wasi-testsuite: {} failed: {failed:?}",
            failed.len()
        ))
    }
}

static APPS_ERROR: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// `apps`, its error kept for `apps_failed`, after the console showed what init said.
fn apps_soft() -> Result {
    if let Err(e) = apps() {
        println!("wasi-test: {e}");
        *APPS_ERROR.lock().unwrap() = Some(e);
    }
    Ok(())
}

fn apps_failed() -> Result {
    APPS_ERROR.lock().unwrap().take().map_or(Ok(()), Err)
}

/// The console steps of a module with SIMD instructions, and one with 60,000
/// functions; then the suite and the applications over SSH (`suite`, `apps`).
pub fn steps() -> Vec<Step<'static>> {
    vec![
        Step::Send("run /usr/share/wasm/simd.wasm; echo code=$?\r"),
        Step::Expect("simd: ok"),
        Step::Expect("code=0"),
        Step::Expect("> "),
        Step::Send("run /usr/local/share/wasm-tests/many.wasm; echo code=$?\r"),
        Step::Expect("code=7"),
        Step::Expect("> "),
        // store lanes at offsets of 64 KiB and more (vendor/wasmi_ir), and the four
        // fuzzer modules that crashed wasmi 2.0.2: right bytes, and out-of-bounds traps.
        Step::Send(REGRESS),
        Step::Expect("store-lane=0"),
        Step::Expect("f1=134"),
        Step::Expect("f2=134"),
        Step::Expect("f3=134"),
        Step::Expect("f4=134"),
        Step::Expect("> "),
        // Past what 1 MiB of memory allows (10,000 functions): refused, saying why.
        Step::Send("run --memory 1 /usr/local/share/wasm-tests/many.wasm; echo code=$?\r"),
        Step::Expect("60001 functions (at most 10000 here; more memory allows more"),
        Step::Expect("code=1"),
        Step::Expect("> "),
    ]
}

/// The regression modules on `/bin/wasm`; `aot_checks` runs them on `/bin/aot`.
pub const REGRESS: &str = "run /usr/local/share/wasm-tests/regress/store-lane.wasm; echo store-lane=$?; \
     run /usr/local/share/wasm-tests/regress/fuzz-100080.wasm > /tmp/rg; echo f1=$?; \
     run /usr/local/share/wasm-tests/regress/fuzz-116081.wasm > /tmp/rg; echo f2=$?; \
     run /usr/local/share/wasm-tests/regress/fuzz-119893.wasm > /tmp/rg; echo f3=$?; \
     run /usr/local/share/wasm-tests/regress/fuzz-129782.wasm > /tmp/rg; echo f4=$?\r";

/// `cargo xtask wasi-test`: the headless build, the suite and the applications, nothing else.
pub fn quick() -> Result {
    HEADLESS.store(true, Ordering::Relaxed);
    // `WASI_CONSOLE=line`: a command run on the console first (its output beside init's);
    // ` ;; ` between lines (`time` takes the rest of its line).
    let console = match std::env::var("WASI_CONSOLE") {
        Ok(line) => format!("{}; echo @@done\r", line.replace(" ;; ", "\r")),
        Err(_) => String::from("echo @@done\r"),
    };
    // the host's TLS servers, for components' `https://` requests.
    super::tls_server()?;
    let r = build(Platform::Qemu, false, false).and_then(|loader| {
        disk_image(&qemu_disk(), None)?;
        boot(
            "wasi-test",
            &loader,
            &[
                Step::Expect("login: "),
                Step::Send("root\r"),
                Step::Expect("Password: "),
                Step::Send("root\r"),
                Step::Expect("New password: "),
                Step::Send("root-pw\r"),
                Step::Expect(": "),
                Step::Send("root-pw\r"),
                Step::Expect("/root> "),
                ssh_authorize_step(),
                Step::Expect("keys-set"),
                Step::Expect("> "),
                Step::Send(console.leak()),
                Step::Expect("@@done"),
                Step::Expect("> "),
            ]
            .into_iter()
            .chain(steps())
            .chain([
                Step::Do(&suite),
                Step::Do(&apps_soft),
                // ADR-42: the same on /bin/aot.
                Step::Do(&super::aot_pass),
                Step::Do(&super::netfilter_pass),
                // What init said meanwhile (a module killed over SSH shows only here).
                Step::Send("echo @@console\r"),
                Step::Expect("@@console"),
                Step::Expect("> "),
                Step::Do(&apps_failed),
                Step::Send("shutdown\r"),
                Step::Expect("Powering off."),
                Step::Off,
            ])
            .collect::<Vec<_>>(),
        )
    });
    HEADLESS.store(false, Ordering::Relaxed);
    r.map(drop)
}

// ---- applications ----

/// A real application, built for `wasm32-wasip1` from its released sources, unchanged
/// (options to the compiler only): its name, and where its sources come from.
pub struct App {
    pub name: &'static str,
    /// `(url, SHA-256)` of the source archive; `None`: from crates.io (`cargo install`).
    source: Option<(&'static str, &'static str)>,
    /// What the application is, for the report.
    pub what: &'static str,
}

pub const APPS: &[App] = &[
    App {
        name: "sqlite3",
        source: Some((
            "https://sqlite.org/2026/sqlite-amalgamation-3540100.zip",
            "0a9c8e34352dad46006aa82836d5383bff9dc6bc9ce5a60553c05aa30e6ad1f9",
        )),
        what: "SQLite 3.54.1 shell (C, public domain)",
    },
    App {
        name: "qjs",
        source: Some((
            "https://github.com/quickjs-ng/quickjs/archive/refs/tags/v0.18.0.tar.gz",
            "28bcd89aa3683fd2a946537e5ce3f11cc46b5cbf3383c7561aaef3df5ff9f1dd",
        )),
        what: "QuickJS-ng 0.18.0 (C, MIT)",
    },
    App {
        name: "rg",
        source: None,
        what: "ripgrep 16.0.0 (Rust, MIT or Unlicense)",
    },
];
const RIPGREP: &str = "16.0.0";

pub fn apps_dir() -> PathBuf {
    root().join("target/wasm-apps")
}

fn brew_prefix(formula: &str) -> Result<String> {
    let out = Command::new("brew")
        .args(["--prefix", formula])
        .output()
        .map_err(|e| format!("brew: {e}"))?;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Downloads `url` into `dir` once, and checks its SHA-256.
pub fn fetch(url: &str, sha256: &str, dir: &Path) -> Result<PathBuf> {
    use sha2::{Digest, Sha256};
    let file = dir.join(url.rsplit('/').next().unwrap());
    if !file.exists() {
        sh(Command::new("curl")
            .args(["-sfL", "--retry", "3", "-o"])
            .arg(&file)
            .arg(url))
        .map_err(|e| format!("{url}: {e} (the Mac must be online)"))?;
    }
    let got: String = Sha256::digest(fs::read(&file).map_err(|e| e.to_string())?)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if got != sha256 {
        let _ = fs::remove_file(&file);
        return Err(format!("{url}: SHA-256 {got}, wanted {sha256}"));
    }
    Ok(file)
}

/// Builds what is missing in `target/wasm-apps` (Q3's tools: clang with wasi-libc, the
/// `wasm32-wasip1` target of rustup). The `.wasm` lose their custom sections.
pub fn build_apps() -> Result {
    let out = apps_dir();
    let src = out.join("src");
    fs::create_dir_all(&src).map_err(|e| e.to_string())?;
    let hint = "brew bundle (llvm, lld, wasi-libc, wasi-runtimes)";
    let clang = || -> Result<Command> {
        let mut c = Command::new(format!("{}/bin/clang", brew_prefix("llvm")?));
        c.args(["--target=wasm32-wasip1", "-O2"]).arg(format!(
            "--sysroot={}/share/wasi-sysroot",
            brew_prefix("wasi-libc")?
        ));
        Ok(c)
    };
    let keep = |built: &Path, name: &str| -> Result {
        let data = fs::read(built).map_err(|e| format!("{}: {e}", built.display()))?;
        fs::write(out.join(format!("{name}.wasm")), strip_custom(&data)?).map_err(|e| e.to_string())
    };
    for app in APPS {
        if out.join(format!("{}.wasm", app.name)).exists() {
            continue;
        }
        println!("wasm-apps: building {}", app.what);
        match (app.name, app.source) {
            ("sqlite3", Some((url, sum))) => {
                let zip = fetch(url, sum, &src)?;
                sh(Command::new("unzip")
                    .args(["-q", "-o"])
                    .arg(&zip)
                    .arg("-d")
                    .arg(&src))?;
                let dir = src.join("sqlite-amalgamation-3540100");
                // No `system()` in WASI: the shell's .system and .shell go
                // (SQLITE_NOHAVE_SYSTEM); signals and the process clocks are wasi-libc's
                // emulations. No file locks (`unix-none`, which upstream's WASI port weighs
                // against its default, `unix-dotfile`): a module owns its directory (ADR-37),
                // and a lock directory a killed module left would refuse its restart.
                sh(clang()?
                    .args([
                        "-DSQLITE_DEFAULT_UNIX_VFS=\"unix-none\"",
                        "-DSQLITE_OMIT_LOAD_EXTENSION",
                        "-DSQLITE_THREADSAFE=0",
                        "-DSQLITE_NOHAVE_SYSTEM",
                        "-D_WASI_EMULATED_SIGNAL",
                        "-D_WASI_EMULATED_PROCESS_CLOCKS",
                        "-D_WASI_EMULATED_GETPID",
                        "-o",
                    ])
                    .arg(src.join("sqlite3.wasm"))
                    .arg(dir.join("shell.c"))
                    .arg(dir.join("sqlite3.c"))
                    .args([
                        "-lwasi-emulated-signal",
                        "-lwasi-emulated-process-clocks",
                        "-lwasi-emulated-getpid",
                    ]))
                .map_err(|e| format!("{e} ({hint})"))?;
                keep(&src.join("sqlite3.wasm"), "sqlite3")?;
            }
            ("qjs", Some((url, sum))) => {
                let tar = fetch(url, sum, &src)?;
                sh(Command::new("tar").arg("xzf").arg(&tar).arg("-C").arg(&src))?;
                let dir = src.join("quickjs-0.18.0");
                // As upstream's CMakeLists.txt builds it for WASI (its 2 MiB stack too).
                let mut c = clang()?;
                c.args([
                    "-D_GNU_SOURCE",
                    "-DQJS_BUILD_LIBC",
                    "-D_WASI_EMULATED_PROCESS_CLOCKS",
                    "-D_WASI_EMULATED_SIGNAL",
                    "-Wl,-z,stack-size=2097152",
                    "-o",
                ])
                .arg(src.join("qjs.wasm"));
                for f in [
                    "qjs.c",
                    "gen/repl.c",
                    "gen/standalone.c",
                    "dtoa.c",
                    "libregexp.c",
                    "libunicode.c",
                    "quickjs.c",
                    "quickjs-libc.c",
                ] {
                    c.arg(dir.join(f));
                }
                c.args([
                    "-lm",
                    "-lwasi-emulated-process-clocks",
                    "-lwasi-emulated-signal",
                ]);
                sh(&mut c).map_err(|e| format!("{e} ({hint})"))?;
                keep(&src.join("qjs.wasm"), "qjs")?;
            }
            ("rg", None) => {
                sh(super::cargo()
                    .args(["install", "-q", "ripgrep", "--version", RIPGREP, "--locked"])
                    .args(["--target", "wasm32-wasip1", "--root"])
                    .arg(src.join("rg"))
                    .arg("--target-dir")
                    .arg(src.join("rg-target")))
                .map_err(|e| format!("{e} (the Mac must be online: crates.io)"))?;
                keep(&src.join("rg/bin/rg.wasm"), "rg")?;
            }
            _ => unreachable!(),
        }
    }
    // What the applications are given in the tests: a script for qjs.
    fs::write(out.join("files.js"), FILES_JS).map_err(|e| e.to_string())?;
    Ok(())
}

/// QuickJS reads and writes files in the directory it is given (`/out`).
const FILES_JS: &str = r#"// QuickJS writes a file, reads it back, appends, lists the directory.
const rows = [];
for (let i = 0; i < 1000; i++) rows.push({ id: i, square: i * i });
let f = std.open("/out/rows.json", "w");
f.puts(JSON.stringify(rows));
f.close();
const back = JSON.parse(std.loadFile("/out/rows.json"));
let sum = 0;
for (const r of back) sum += r.square;
f = std.open("/out/rows.json", "a");
f.puts("\n");
f.close();
const [names] = os.readdir("/out");
const [st] = os.stat("/out/rows.json");
print(`qjs: ${back.length} rows, sum of squares ${sum}, ${st.size} bytes, files: ${names.filter(n => !n.startsWith(".")).sort().join(",")}`);
"#;

/// Over SSH, as a user would: SQLite (100,000 rows; a write killed half-way, then the
/// database checked), QuickJS (a script reading and writing files), ripgrep (a search in a
/// directory given).
pub fn apps() -> Result {
    let dir = format!("{GUEST_DIR}/apps");
    let ssh = |cmd: &str| -> Result<String> {
        let (_, out) = ssh_run(&["root@127.0.0.1", cmd], &[], None)?;
        Ok(out.replace("\r\n", "\n"))
    };
    let start = std::time::Instant::now();
    // SQLite: a table of 100,000 rows in one transaction, counted.
    // `-list`: plain lines (SSH sessions have a terminal: the shell would draw boxes).
    let run = super::run_cmd();
    let sql = format!("{run} --memory 32 --dir /root/sql:/ {dir}/sqlite3.wasm -list /k.db");
    // compiled, the 3,000,000 rows take about 4 s: killed after 1 s there.
    let wait = if run.contains("aot") { 1 } else { 4 };
    // `/bin/wasm` execs `/bin/aot`, which then has the process (and its name).
    let victim = if run.contains("aot") { "aot" } else { "wasm" };
    let out = ssh(&format!(
        "rm -r /root/sql; mkdir /root/sql; {sql} \"CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT); \
         WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x<100000) \
         INSERT INTO t(v) SELECT hex(randomblob(16)) FROM c; SELECT 'rows=' || count(*) FROM t;\"; echo @@exit=$?"
    ))?;
    if !out.contains("rows=100000") || !out.contains("@@exit=0") {
        return Err(format!("sqlite3: 100,000 rows: {out:?}"));
    }
    let wrote = start.elapsed().as_secs_f64();
    // A transaction of 3,000,000 more rows, killed half-way: the journal it left rolls it back.
    // on a busy host the journal came after `wait` (the earlier flake): up to 4 s
    // more, a second at a time, only while it is not there (the shell has `||`, no loops).
    let more = "ls /root/sql/k.db-journal || sleep 1; ".repeat(4);
    let out = ssh(&format!(
        "{} \"WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x<3000000) \
         INSERT INTO t(v) SELECT hex(randomblob(16)) FROM c;\" & sleep {wait}; {more}ls /root/sql; kill {victim}; echo killed=$?",
        sql.replacen("run ", "wasm ", 1)
    ))?;
    if !out.contains("k.db-journal") || !out.contains("killed=0") {
        return Err(format!("sqlite3: killing a write: {out:?}"));
    }
    // What was left (sizes) and who still runs, for the error below (a journal
    // left after the reopen, seen twice under TCG).
    let before = ssh("ls -l /root/sql; ps")?;
    let out = ssh(&format!(
        "{sql} \"PRAGMA integrity_check; SELECT 'rows=' || count(*) FROM t;\"; echo @@exit=$?; ls /root/sql"
    ))?;
    let mut out = out;
    // killed before SQLite's first journal sync (likelier under TCG), the journal's
    // header still has a zero magic: not hot (the database was not touched yet), so SQLite
    // ignores it and leaves the file. The next write transaction takes it over and removes it.
    if out.contains("k.db-journal") && out.contains("rows=100000") {
        out = ssh(&format!(
            "{sql} \"BEGIN; DELETE FROM t WHERE id = 1; ROLLBACK; PRAGMA integrity_check; \
             SELECT 'rows=' || count(*) FROM t;\"; echo @@exit=$?; ls /root/sql"
        ))?;
    }
    if !out.contains("\nok\n") && !out.starts_with("ok\n")
        || !out.contains("rows=100000")
        || out.contains("k.db-journal")
    {
        return Err(format!(
            "sqlite3: after the kill: {out:?}; before the reopen: {before:?}"
        ));
    }
    println!(
        "apps: sqlite3: 100,000 rows in {wrote:.1} s; a write of 3,000,000 killed after {wait} s; reopened: integrity_check ok, 100,000 rows, the journal rolled back"
    );
    // QuickJS: a script that writes, reads and appends to files in the directory it is given.
    let out = ssh(&format!(
        "rm -r /root/qjs; mkdir /root/qjs; {run} --memory 32 --dir {dir}:/app --dir /root/qjs:/out {dir}/qjs.wasm --std /app/files.js; echo @@exit=$?"
    ))?;
    if !out.contains("qjs: 1000 rows, sum of squares 332833500,")
        || !out.contains("files: rows.json")
        || !out.contains("@@exit=0")
    {
        return Err(format!("qjs: {out:?}"));
    }
    println!(
        "apps: {}",
        out.lines().find(|l| l.starts_with("qjs:")).unwrap_or("")
    );
    // ripgrep: a search in /etc (given as /etc), and a count in the test suite's sources.
    let out = ssh(&format!(
        "{run} --dir /etc:/etc {dir}/rg.wasm --no-config --no-heading -n daemon /etc; echo @@exit=$?"
    ))?;
    if !out.contains("/etc/services:")
        || !out.contains("[daemon httpd]")
        || !out.contains("@@exit=0")
    {
        return Err(format!("rg: {out:?}"));
    }
    let out = ssh(&format!(
        "{run} --dir {GUEST_DIR}/wasi-testsuite:/suite {dir}/rg.wasm --no-config -l root /suite; echo @@exit=$?"
    ))?;
    let found = out.lines().filter(|l| l.ends_with(".json")).count();
    if found < 40 || !out.contains("@@exit=0") {
        return Err(format!("rg: {found} files in the suite: {out:?}"));
    }
    println!("apps: rg: found 'daemon' in /etc/services; {found} test configurations name a root");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_of_the_tests() {
        let j = parse_json(
            r#"{ "args": ["first", "the \"second\" arg", "3"], "env": {"c": "new\nline"},
                 "exit_code": 33, "root": "fs-tests.dir", "stdout": "héllo", "x": [true, null, -1.5e2] }"#,
        )
        .unwrap();
        let text = r#"{"args": ["first", "the \"second\" arg", "3"], "env": {"c": "new\nline"}, "exit_code": 33, "root": "fs-tests.dir", "stdout": "héllo"}"#;
        let c = case("as", "t", Some(text)).unwrap();
        assert_eq!(c.args, ["first", "the \"second\" arg", "3"]);
        assert_eq!(c.env, [("c".to_string(), "new\nline".to_string())]);
        assert_eq!((c.exit_code, c.root.as_deref()), (33, Some("fs-tests.dir")));
        assert_eq!(c.stdout.as_deref(), Some("héllo"));
        assert_eq!(
            j.get("x"),
            Some(&Json::Arr(vec![
                Json::Bool(true),
                Json::Null,
                Json::Num(-150.0)
            ]))
        );
        assert!(parse_json("{\"a\": }").is_err());
        assert!(parse_json("[1, 2").is_err());
    }

    #[test]
    fn commands_and_judging() {
        let c = case(
            "as",
            "args",
            Some(r#"{"args": ["it's", "b c"], "exit_code": 2}"#),
        )
        .unwrap();
        let cmd = command(&c);
        assert!(
            cmd.starts_with(
                "run --memory 16 /usr/local/share/wasm-tests/wasi-testsuite/as/args.wasm 'it'\\''s' 'b c'"
            ),
            "{cmd}"
        );
        assert_eq!(judge(&c, "x\r\n@@exit=2\r\n"), Ok(()));
        assert!(judge(&c, "@@exit=0\n").is_err());
        let c = case("as", "out", Some(r#"{"stdout": "hello"}"#)).unwrap();
        assert_eq!(judge(&c, "hello@@exit=0\n"), Ok(()));
        assert!(judge(&c, "hello\n@@exit=0\n").is_err());
    }

    #[test]
    fn strips_custom_sections_only() {
        // A custom section, a type section, a custom section whose size takes two bytes.
        let m = b"\0asm\x01\0\0\0\x00\x03abc\x01\x04\x01\x60\0\0\x00\x81\x00\x00";
        assert_eq!(
            strip_custom(m).unwrap(),
            b"\0asm\x01\0\0\0\x01\x04\x01\x60\0\0".to_vec()
        );
        assert!(strip_custom(b"\0asm\x01\0\0\0\x01\x09").is_err());
    }

    #[test]
    fn vendored_suite_reads() {
        let cases = cases().unwrap();
        assert!(cases.len() >= 70, "{}", cases.len());
        for id in EXCEPTIONS
            .iter()
            .map(|(id, _)| *id)
            .chain(LINK_TESTS.iter().copied())
        {
            assert!(cases.iter().any(|c| c.id == id), "{id} is not a test");
        }
    }
}
