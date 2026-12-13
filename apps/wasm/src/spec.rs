//! `wasm --spec <dir>` and `aot --spec <dir>`: one file of the WebAssembly
//! specification tests, converted on the host (`cargo xtask spec`, xtask/src/spec.rs), on this
//! program's engine. The engines' side is `Engine`: `spec_wasmi.rs`, `spec_aot.rs`.
//!
//! The directory holds `script`, `mods.bin` and, for `/bin/aot`, `all.aot`. The script's lines:
//!
//! | Line | Meaning |
//! |---|---|
//! | `bin M OFF LEN` | module M's binary in `mods.bin` |
//! | `need M P,P` | the proposals module M needs (`-`: none, `?`: unknown) |
//! | `imports M NAME,NAME` | the modules module M imports from (`-`: none) |
//! | `aotrefused M WHY` | Wasmtime's compiler on the host refused module M |
//! | `aotharness M WHY` | module M is not in `all.aot` (a component cannot hold it) |
//! | `inst LINE I M` | instantiate module M as instance I |
//! | `reg LINE I NAME` | instance I's exports are imports from NAME |
//! | `do LINE ACTION` | the action succeeds |
//! | `ret LINE ACTION = R...` | it returns R... |
//! | `trap`, `exh`, `exc` `LINE ACTION` | it traps; runs out of stack; throws |
//! | `trapinst LINE M`, `unlink LINE M` | instantiating module M traps; does not link |
//! | `invalid LINE M HOST` | module M is refused (HOST: whether Wasmtime's compiler did) |
//! | `skipped N` | directives the host converted for no engine here |
//!
//! ACTION: `c I NAME ARG...` (a call) or `g I NAME` (a global). NAME: `x` and hex bytes. Values:
//! `i32:HEX`, `i64:HEX`, `f32:BITS`, `f64:BITS`, `v128:HEX`, `nullfunc`, `nullextern`,
//! `nullany`, `nullexn`, `extern:N`, `host:N` (an `anyref` made from an `externref`); results
//! also `f32:nanc` (canonical NaN), `f32:nana` (arithmetic NaN), `v128f32:L,L,L,L`,
//! `v128f64:L,L`, `null`, `func`, `extern`, `any`, `eq`, `struct`, `array`, `i31`, and `A/B`
//! (either).
//!
//! The output: a line for each failure (`@@fail`) and for the first refusals (`@@refused`),
//! then `@@spec NAME pass=P fail=F refused=R notrun=N skipped=S`:
//! - refused: a module this engine does not take, needing a proposal it does not have. Refusing
//!   one whose proposals it says it has (`Engine::SUPPORTS`) is a failure;
//! - notrun: a module the harness cannot give it (`aotharness`), or a value it has no type for;
//! - skipped: what used a refused or failed instance (or imports from one), and the host's
//!   `skipped`.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use libos::println;

/// A value, engine-neutral. GC's values and exceptions come from `/bin/aot` only (this file is
/// in both programs).
#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub(crate) enum Val {
    I32(u32),
    I64(u64),
    F32(u32),
    F64(u64),
    V128(u128),
    NullFunc,
    NullExtern,
    /// A null of `any` or a type below it (GC).
    NullAny,
    NullExn,
    Func,
    Extern(u32),
    /// A non-null `externref` that holds no number (`extern.convert_any` of an `i31`, ...).
    ExternOther,
    /// `anyref`s (GC): made from `extern:N`, an `i31`, a struct, an array, or other.
    Host(u32),
    I31,
    Struct,
    Array,
    Any,
    /// A value of a type no check here knows (an exception reference).
    Other,
}

/// How an action or an instantiation went wrong.
#[allow(dead_code)]
pub(crate) enum Fail {
    Trap(String),
    Exhausted,
    /// An exception no handler caught.
    Exception,
    /// Instantiation: not a trap (an import missing or of the wrong type).
    Link(String),
    /// The engine has no type for a value the test passes.
    NoType(String),
    Other(String),
}

pub(crate) trait Engine {
    /// The proposals the engine takes, by `xtask/src/spec.rs`'s names.
    const SUPPORTS: &'static [&'static str];
    /// Whether invalid modules were checked by the host's compiler (`invalid`'s HOST).
    const ON_HOST: bool;
    /// Compiles module `m` (`bytes`); why not if the engine refuses it.
    fn load(&mut self, m: usize, bytes: &[u8]) -> Result<(), String>;
    fn instantiate(&mut self, i: usize, m: usize) -> Result<(), Fail>;
    fn register(&mut self, i: usize, name: &str) -> Result<(), String>;
    fn call(&mut self, i: usize, name: &str, args: &[Val]) -> Result<Vec<Val>, Fail>;
    fn get(&mut self, i: usize, name: &str) -> Result<Val, Fail>;
}

/// A module's memory may grow to this much here (`/bin/wasm`'s default, 16 MiB, is less than
/// some tests grow to).
pub(crate) const MEMORY_MIB: usize = 256;

/// Failures and refusals printed per file, at most.
const SHOWN: usize = 20;

#[derive(Default)]
struct Tally {
    pass: usize,
    fail: usize,
    refused: usize,
    notrun: usize,
    skipped: usize,
    refusals_shown: usize,
}

impl Tally {
    fn fail(&mut self, name: &str, line: &str, why: &str) {
        self.fail += 1;
        if self.fail <= SHOWN {
            println!("@@fail {name}:{line}: {why}");
        }
    }
}

fn name(hex: &str) -> String {
    let b = hex.strip_prefix('x').unwrap_or(hex).as_bytes();
    let byte = |i: usize| {
        let d = |c: u8| (c as char).to_digit(16).unwrap_or(0) as u8;
        d(b[i]) << 4 | d(b[i + 1])
    };
    let bytes: Vec<u8> = (0..b.len() / 2).map(|i| byte(i * 2)).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn arg(t: &str) -> Result<Val, String> {
    let (k, v) = t.split_once(':').unwrap_or((t, ""));
    let num = |v: &str| u128::from_str_radix(v, 16).map_err(|_| format!("bad value {t}"));
    Ok(match k {
        "i32" => Val::I32(num(v)? as u32),
        "i64" => Val::I64(num(v)? as u64),
        "f32" => Val::F32(num(v)? as u32),
        "f64" => Val::F64(num(v)? as u64),
        "v128" => Val::V128(num(v)?),
        "nullfunc" => Val::NullFunc,
        "nullextern" => Val::NullExtern,
        "nullany" => Val::NullAny,
        "nullexn" => Val::NullExn,
        "extern" => Val::Extern(num(v)? as u32),
        "host" => Val::Host(num(v)? as u32),
        _ => return Err(format!("an argument of no type here ({t})")),
    })
}

fn f32_matches(p: &str, b: u32) -> bool {
    let nan = b & 0x7f80_0000 == 0x7f80_0000 && b & 0x007f_ffff != 0;
    match p {
        "nanc" => b & 0x7fff_ffff == 0x7fc0_0000,
        "nana" => nan && b & 0x0040_0000 != 0,
        _ => u32::from_str_radix(p, 16) == Ok(b),
    }
}

fn f64_matches(p: &str, b: u64) -> bool {
    let nan = b & 0x7ff0_0000_0000_0000 == 0x7ff0_0000_0000_0000 && b & 0x000f_ffff_ffff_ffff != 0;
    match p {
        "nanc" => b & 0x7fff_ffff_ffff_ffff == 0x7ff8_0000_0000_0000,
        "nana" => nan && b & 0x0008_0000_0000_0000 != 0,
        _ => u64::from_str_radix(p, 16) == Ok(b),
    }
}

/// Whether `got` is what the result token `t` says.
fn matches(t: &str, got: Val) -> bool {
    if t.contains('/') {
        return t.split('/').any(|a| matches(a, got));
    }
    let (k, v) = t.split_once(':').unwrap_or((t, ""));
    match (k, got) {
        ("i32", Val::I32(x)) => u32::from_str_radix(v, 16) == Ok(x),
        ("i64", Val::I64(x)) => u64::from_str_radix(v, 16) == Ok(x),
        ("f32", Val::F32(x)) => f32_matches(v, x),
        ("f64", Val::F64(x)) => f64_matches(v, x),
        ("v128", Val::V128(x)) => u128::from_str_radix(v, 16) == Ok(x),
        ("v128f32", Val::V128(x)) => v
            .split(',')
            .enumerate()
            .all(|(i, l)| f32_matches(l, (x >> (32 * i)) as u32)),
        ("v128f64", Val::V128(x)) => v
            .split(',')
            .enumerate()
            .all(|(i, l)| f64_matches(l, (x >> (64 * i)) as u64)),
        ("null", Val::NullFunc | Val::NullExtern | Val::NullAny | Val::NullExn) => true,
        ("func", Val::Func) => true,
        ("extern", Val::Extern(n)) => v.is_empty() || u32::from_str_radix(v, 16) == Ok(n),
        ("extern", Val::ExternOther) => v.is_empty(),
        ("host", Val::Host(n)) => u32::from_str_radix(v, 16) == Ok(n),
        ("any", Val::Any | Val::Host(_) | Val::I31 | Val::Struct | Val::Array) => true,
        ("eq", Val::I31 | Val::Struct | Val::Array) => true,
        ("i31", Val::I31) | ("struct", Val::Struct) | ("array", Val::Array) => true,
        _ => false,
    }
}

fn show(v: &[Val]) -> String {
    let mut s = String::new();
    for x in v {
        let t = match *x {
            Val::I32(x) => format!("i32:{x:x}"),
            Val::I64(x) => format!("i64:{x:x}"),
            Val::F32(x) => format!("f32:{x:x}"),
            Val::F64(x) => format!("f64:{x:x}"),
            Val::V128(x) => format!("v128:{x:x}"),
            Val::NullFunc => "nullfunc".into(),
            Val::NullExtern => "nullextern".into(),
            Val::Func => "func".into(),
            Val::Extern(n) => format!("extern:{n:x}"),
            Val::Host(n) => format!("host:{n:x}"),
            Val::NullAny => "nullany".into(),
            Val::NullExn => "nullexn".into(),
            Val::ExternOther => "extern".into(),
            Val::I31 => "i31".into(),
            Val::Struct => "struct".into(),
            Val::Array => "array".into(),
            Val::Any => "any".into(),
            Val::Other => "other".into(),
        };
        s.push(' ');
        s.push_str(&t);
    }
    s
}

/// What the script knows of a module.
#[derive(Default)]
struct Module {
    at: (usize, usize),
    needs: String,
    imports: Vec<String>,
    /// Refused on the host (Wasmtime), or not in `all.aot`.
    host: Option<(bool, String)>,
    /// Compiled: `Some(Ok)`, refused: `Some(Err(why))`.
    loaded: Option<Result<(), String>>,
}

/// Runs the file in `dir` on `e`; prints the results (module doc). The exit code: 0 when
/// nothing failed.
pub(crate) fn run<E: Engine>(dir: &str, e: &mut E) -> i64 {
    let read = |f: &str| libos::fs::read(&format!("{dir}/{f}"));
    let (Ok(script), Ok(mods)) = (read("script"), read("mods.bin")) else {
        println!("@@spec {dir}: no script or mods.bin there");
        return 2;
    };
    let script = String::from_utf8_lossy(&script);
    let file = dir.rsplit('/').next().unwrap_or(dir);
    let mut t = Tally::default();
    let mut modules: BTreeMap<usize, Module> = BTreeMap::new();
    // Instances that exist; the others' commands are skipped.
    let mut live: BTreeMap<usize, ()> = BTreeMap::new();
    // Names registered for instances that do not exist: a module importing from one is skipped.
    let mut dead: Vec<String> = Vec::new();
    for line in script.lines() {
        let w: Vec<&str> = line.split(' ').collect();
        let num = |i: usize| w.get(i).and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
        let rest = |i: usize| w.get(i..).map(|r| r.join(" ")).unwrap_or_default();
        match w[0] {
            "bin" => {
                let m = modules.entry(num(1)).or_default();
                m.at = (num(2), num(3));
            }
            "need" => modules.entry(num(1)).or_default().needs = rest(2),
            "imports" => {
                modules.entry(num(1)).or_default().imports =
                    w[2].split(',').filter(|n| *n != "-").map(name).collect();
            }
            "aotrefused" | "aotharness" if E::ON_HOST => {
                modules.entry(num(1)).or_default().host = Some((w[0] == "aotharness", rest(2)));
            }
            "skipped" => t.skipped += num(1),
            "inst" | "trapinst" | "unlink" => {
                let (l, m) = (w[1], if w[0] == "inst" { num(3) } else { num(2) });
                if modules
                    .get(&m)
                    .is_some_and(|x| x.imports.iter().any(|n| dead.contains(n)))
                {
                    t.skipped += 1;
                    continue;
                }
                match load(e, &mut modules, m, &mods) {
                    Load::Ok => {}
                    Load::Refused(why) => {
                        let needs = &modules[&m].needs;
                        let claimed = needs != "?"
                            && needs
                                .split(',')
                                .all(|p| p == "-" || E::SUPPORTS.contains(&p));
                        if claimed {
                            t.fail(
                                file,
                                l,
                                &format!("refused a module it supports ({needs}): {why}"),
                            );
                        } else {
                            t.refused += 1;
                            if t.refusals_shown < 3 {
                                t.refusals_shown += 1;
                                println!("@@refused {file}:{l}: needs {needs}: {why}");
                            }
                        }
                        continue;
                    }
                    Load::NotRun => {
                        t.notrun += 1;
                        continue;
                    }
                }
                let i = if w[0] == "inst" { num(2) } else { usize::MAX };
                match (w[0], e.instantiate(i, m)) {
                    ("inst", Ok(())) => {
                        live.insert(i, ());
                        t.pass += 1;
                    }
                    ("inst", Err(f)) => t.fail(file, l, &format!("instantiating: {}", why(&f))),
                    ("trapinst", Err(Fail::Trap(_))) => t.pass += 1,
                    ("unlink", Err(Fail::Link(_))) => t.pass += 1,
                    (_, Ok(())) => t.fail(file, l, "instantiated"),
                    (_, Err(f)) => t.fail(file, l, &format!("instantiating: {}", why(&f))),
                }
            }
            "invalid" => {
                let ok = if E::ON_HOST {
                    w.get(3) == Some(&"ok")
                } else {
                    let (at, len) = modules.get(&num(2)).map_or((0, 0), |m| m.at);
                    mods.get(at..at + len)
                        .is_some_and(|b| e.load(num(2), b).is_err())
                };
                if ok {
                    t.pass += 1;
                } else {
                    t.fail(file, w[1], "an invalid or malformed module was accepted");
                }
            }
            "reg" => {
                let n = name(w[3]);
                if !live.contains_key(&num(2)) {
                    dead.push(n);
                } else {
                    dead.retain(|d| *d != n);
                    if let Err(why) = e.register(num(2), &n) {
                        t.fail(file, w[1], &format!("register: {why}"));
                    }
                }
            }
            "do" | "ret" | "trap" | "exh" | "exc" => {
                let l = w[1];
                let i = num(3);
                if !live.contains_key(&i) {
                    t.skipped += 1;
                    continue;
                }
                let end = w.iter().position(|&x| x == "=").unwrap_or(w.len());
                let got = match w[2] {
                    "g" => e.get(i, &name(w[4])).map(|v| alloc::vec![v]),
                    _ => match w[5..end]
                        .iter()
                        .map(|a| arg(a))
                        .collect::<Result<Vec<_>, _>>()
                    {
                        Ok(args) => e.call(i, &name(w[4]), &args),
                        Err(why) => Err(Fail::NoType(why)),
                    },
                };
                match (w[0], got) {
                    (_, Err(Fail::NoType(_))) => t.notrun += 1,
                    ("do", Ok(_)) => t.pass += 1,
                    ("ret", Ok(v)) => {
                        // `ret ... =` with nothing after: no results (the line may end in a space).
                        let want: Vec<&str> = w[end + 1..]
                            .iter()
                            .copied()
                            .filter(|t| !t.is_empty())
                            .collect();
                        if want.len() == v.len() && want.iter().zip(&v).all(|(t, &g)| matches(t, g))
                        {
                            t.pass += 1;
                        } else {
                            t.fail(
                                file,
                                l,
                                &format!("returned{}, not {}", show(&v), want.join(" ")),
                            );
                        }
                    }
                    ("trap", Err(Fail::Trap(_))) => t.pass += 1,
                    ("exh", Err(Fail::Exhausted)) => t.pass += 1,
                    ("exc", Err(Fail::Exception)) => t.pass += 1,
                    (_, Ok(v)) => t.fail(
                        file,
                        l,
                        &format!("returned{} ({} expected)", show(&v), w[0]),
                    ),
                    (_, Err(f)) => t.fail(file, l, &why(&f)),
                }
            }
            _ => {}
        }
    }
    println!(
        "@@spec {file} pass={} fail={} refused={} notrun={} skipped={}",
        t.pass, t.fail, t.refused, t.notrun, t.skipped
    );
    i64::from(t.fail != 0)
}

fn why(f: &Fail) -> String {
    match f {
        Fail::Trap(m) => format!("trap: {m}"),
        Fail::Exhausted => "stack exhausted".into(),
        Fail::Exception => "an exception no handler caught".into(),
        Fail::Link(m) => format!("link: {m}"),
        Fail::NoType(m) | Fail::Other(m) => m.clone(),
    }
}

enum Load {
    Ok,
    Refused(String),
    NotRun,
}

/// Module `m` compiled, once.
fn load<E: Engine>(
    e: &mut E,
    modules: &mut BTreeMap<usize, Module>,
    m: usize,
    mods: &[u8],
) -> Load {
    let Some(module) = modules.get_mut(&m) else {
        return Load::Refused(String::from("no such module in the script"));
    };
    if let Some((harness, why)) = &module.host {
        return if *harness {
            Load::NotRun
        } else {
            Load::Refused(why.clone())
        };
    }
    let loaded = module.loaded.get_or_insert_with(|| {
        let (at, len) = module.at;
        match mods.get(at..at + len) {
            Some(b) => e.load(m, b),
            None => Err(String::from("mods.bin is shorter than the script says")),
        }
    });
    match loaded {
        Ok(()) => Load::Ok,
        Err(why) => Load::Refused(why.clone()),
    }
}
