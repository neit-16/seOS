//! the WebAssembly specification tests on seOS, on both engines (`cargo xtask spec`).
//!
//! The tests are WebAssembly/testsuite at the commit Wasmtime 51 tests with (`TESTSUITE`): the
//! core (WebAssembly 3.0, which holds SIMD, GC, exceptions, memory64, ...) and the proposals
//! not in it yet. On the host, each `.wast` file becomes a directory of
//! `/usr/local/share/spec` (`install`):
//! - `script`: the file's commands, one a line (the format: `apps/wasm/src/spec.rs`);
//! - `mods.bin`: every module's binary, valid or not, for `/bin/wasm` (wasmi);
//! - `all.aot`: the valid modules in one component, each exported as `m<N>`, compiled and
//!   signed for `/bin/aot` (Wasmtime). A process has one code region (ADR-42), and one module
//!   compiled on its own is 137 KB at least.
//!
//! Wasmtime compiles on the host, so the modules a test says are invalid or malformed are
//! checked here, with `/bin/aot`'s settings (`aotc::engine`); the script carries the verdict.
//! Each valid module's script line names the proposals it needs (validated without each one in
//! turn): an engine that refuses a module it says it supports fails.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use wasmparser::WasmFeatures as F;
use wast::core::{AbstractHeapType, HeapType, NanPattern, V128Pattern, WastArgCore, WastRetCore};
use wast::parser::{self, ParseBuffer};
use wast::{QuoteWat, Wast, WastArg, WastDirective, WastExecute, WastRet, Wat};

use std::sync::atomic::{AtomicBool, Ordering};

use super::{
    HEADLESS, Platform, Result, Step, aotc, boot, build, disk_image, qemu_disk, root, sh,
    ssh_authorize_step, ssh_run,
};

/// WebAssembly/testsuite, as Wasmtime 51 pins it (`tests/spec_testsuite`).
pub const TESTSUITE: &str = "44f1503f98409fa3737437bf9449a37a5def4210";

/// Where the tests are on the guest.
pub const GUEST_DIR: &str = "/usr/local/share/spec";

/// The proposals a module may need, by wasmparser's feature.
const PROPOSALS: &[(&str, F)] = &[
    ("mutable-global", F::MUTABLE_GLOBAL),
    ("saturating-float-to-int", F::SATURATING_FLOAT_TO_INT),
    ("sign-extension", F::SIGN_EXTENSION),
    ("multi-value", F::MULTI_VALUE),
    ("bulk-memory", F::BULK_MEMORY),
    ("bulk-memory-opt", F::BULK_MEMORY_OPT),
    ("reference-types", F::REFERENCE_TYPES),
    // `externref` and the other reference types beyond `funcref` (Wasmtime has them with GC only).
    ("gc-types", F::GC_TYPES),
    ("call-indirect-overlong", F::CALL_INDIRECT_OVERLONG),
    ("simd", F::SIMD),
    ("relaxed-simd", F::RELAXED_SIMD),
    ("tail-call", F::TAIL_CALL),
    ("extended-const", F::EXTENDED_CONST),
    ("multi-memory", F::MULTI_MEMORY),
    ("memory64", F::MEMORY64),
    ("function-references", F::FUNCTION_REFERENCES),
    ("gc", F::GC),
    ("exceptions", F::EXCEPTIONS),
    ("legacy-exceptions", F::LEGACY_EXCEPTIONS),
    ("threads", F::THREADS),
    ("custom-page-sizes", F::CUSTOM_PAGE_SIZES),
    ("wide-arithmetic", F::WIDE_ARITHMETIC),
    ("custom-descriptors", F::CUSTOM_DESCRIPTORS),
    ("compact-imports", F::COMPACT_IMPORTS),
    ("stack-switching", F::STACK_SWITCHING),
    ("shared-everything-threads", F::SHARED_EVERYTHING_THREADS),
];

/// The testsuite at `TESTSUITE`, fetched once into `target/spec/testsuite`.
pub fn testsuite() -> Result<PathBuf> {
    let dir = root().join("target/spec/testsuite");
    let git = |args: &[&str]| sh(Command::new("git").arg("-C").arg(&dir).args(args));
    if !dir.join(".git").exists() {
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        git(&["init", "-q"])?;
        git(&[
            "remote",
            "add",
            "origin",
            "https://github.com/WebAssembly/testsuite",
        ])?;
    }
    let head = Command::new("git")
        .arg("-C")
        .arg(&dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    if head != TESTSUITE {
        git(&["fetch", "-q", "--depth", "1", "origin", TESTSUITE])?;
        git(&["checkout", "-q", "FETCH_HEAD"])?;
    }
    Ok(dir)
}

/// Every `.wast` file to run (relative to the testsuite), sorted.
fn files(suite: &Path) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut add = |dir: &str| -> Result {
        for e in fs::read_dir(suite.join(dir)).map_err(|e| format!("{dir}: {e}"))? {
            let p = e.map_err(|e| e.to_string())?.path();
            let rel = p.strip_prefix(suite).unwrap().to_string_lossy().to_string();
            if p.extension().is_some_and(|x| x == "wast") {
                out.push(rel);
            }
        }
        Ok(())
    };
    add("")?;
    add("legacy")?;
    add("custom")?;
    for e in fs::read_dir(suite.join("proposals")).map_err(|e| e.to_string())? {
        let p = e.map_err(|e| e.to_string())?.path();
        add(&p.strip_prefix(suite).unwrap().to_string_lossy())?;
    }
    out.sort();
    Ok(out)
}

/// The proposal a file tests, for the report: its directory, or for the core's files, their
/// name (the core holds the proposals WebAssembly 3.0 took in).
pub fn group(rel: &str) -> String {
    if let Some(p) = rel.strip_prefix("proposals/") {
        return p.split('/').next().unwrap().to_string();
    }
    if rel.starts_with("legacy/") {
        return "legacy-exceptions".into();
    }
    if rel.starts_with("custom/") {
        return "annotations".into();
    }
    let stem = rel.trim_end_matches(".wast");
    let any = |names: &[&str]| names.contains(&stem);
    let g = if stem.starts_with("simd_") {
        "simd"
    } else if stem.contains("relaxed") {
        "relaxed-simd"
    } else if (stem.ends_with("64") && !any(&["i64", "f64"])) || stem.starts_with("memory64") {
        "memory64"
    } else if any(&["return_call", "return_call_indirect"]) {
        "tail-call"
    } else if any(&["throw", "throw_ref", "try_table", "tag"]) {
        "exceptions"
    } else if stem.starts_with("array")
        || stem.starts_with("br_on_cast")
        || stem.starts_with("type-")
        || any(&[
            "binary-gc",
            "extern",
            "i31",
            "ref_cast",
            "ref_eq",
            "ref_test",
            "struct",
        ])
    {
        "gc"
    } else if any(&[
        "call_ref",
        "return_call_ref",
        "br_on_null",
        "br_on_non_null",
        "ref_as_non_null",
        "local_init",
    ]) {
        "function-references"
    } else if any(&[
        "bulk",
        "memory_copy",
        "memory_fill",
        "memory_init",
        "table_copy",
        "table_init",
    ]) {
        "bulk-memory"
    } else if any(&[
        "ref_null",
        "ref_is_null",
        "ref_func",
        "table_get",
        "table_set",
        "table_size",
        "table_grow",
        "table_fill",
    ]) {
        "reference-types"
    // The multi-memory proposal's copies of core files: `load0.wast`, `memory-multi.wast`.
    } else if (stem.ends_with(|c: char| c.is_ascii_digit())
        && !any(&["i32", "i64", "f32", "f64", "binary-leb128"]))
        || stem.contains("-multi")
    {
        "multi-memory"
    } else {
        "core"
    };
    g.into()
}

/// What a module needs beyond WebAssembly 1.0: the proposals without which it is invalid;
/// `?` if it is invalid even with every one.
fn needs(bytes: &[u8]) -> String {
    let valid = |f: F| {
        wasmparser::Validator::new_with_features(f)
            .validate_all(bytes)
            .is_ok()
    };
    if !valid(F::all()) {
        return "?".into();
    }
    let n: Vec<&str> = PROPOSALS
        .iter()
        .filter(|(_, f)| !valid(F::all().difference(*f)))
        .map(|(n, _)| *n)
        .collect();
    if n.is_empty() {
        "-".into()
    } else {
        n.join(",")
    }
}

/// Whether a component may hold `bytes`: one with an import twice is valid alone, not there.
fn in_component(bytes: &[u8]) -> std::result::Result<(), String> {
    let mut c = wasm_encoder::Component::new();
    c.section(&wasm_encoder::RawSection {
        id: wasm_encoder::ComponentSectionId::CoreModule.into(),
        data: bytes,
    });
    wasmparser::Validator::new_with_features(F::all())
        .validate_all(&c.finish())
        .map(drop)
        .map_err(|e| format!("a component cannot hold it: {}", e.message()))
}

/// The modules `bytes` imports from, each once (`-`: none).
fn imports(bytes: &[u8]) -> String {
    let mut names: Vec<String> = Vec::new();
    for payload in wasmparser::Parser::new(0).parse_all(bytes) {
        if let Ok(wasmparser::Payload::ImportSection(r)) = payload {
            for i in r.into_imports().flatten() {
                let n = hex(i.module.as_bytes());
                if !names.contains(&n) {
                    names.push(n);
                }
            }
        }
    }
    if names.is_empty() {
        "-".into()
    } else {
        names.join(",")
    }
}

fn hex(s: &[u8]) -> String {
    let mut out = String::from("x");
    for b in s {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn arg(a: &WastArg) -> Option<String> {
    let WastArg::Core(a) = a else { return None };
    Some(match a {
        WastArgCore::I32(v) => format!("i32:{:x}", *v as u32),
        WastArgCore::I64(v) => format!("i64:{:x}", *v as u64),
        WastArgCore::F32(f) => format!("f32:{:x}", f.bits),
        WastArgCore::F64(f) => format!("f64:{:x}", f.bits),
        WastArgCore::V128(c) => format!("v128:{:x}", u128::from_le_bytes(c.to_le_bytes())),
        WastArgCore::RefNull(HeapType::Abstract { ty, .. }) => {
            use AbstractHeapType as A;
            match ty {
                A::Func | A::NoFunc => "nullfunc",
                A::Extern | A::NoExtern => "nullextern",
                A::Any | A::Eq | A::I31 | A::Struct | A::Array | A::None => "nullany",
                A::Exn | A::NoExn => "nullexn",
                _ => "nullother",
            }
            .into()
        }
        WastArgCore::RefNull(_) => "nullother".into(),
        WastArgCore::RefExtern(n) => format!("extern:{n:x}"),
        WastArgCore::RefHost(n) => format!("host:{n:x}"),
    })
}

fn nan32(p: &NanPattern<wast::token::F32>) -> String {
    match p {
        NanPattern::CanonicalNan => "nanc".into(),
        NanPattern::ArithmeticNan => "nana".into(),
        NanPattern::Value(f) => format!("{:x}", f.bits),
    }
}

fn nan64(p: &NanPattern<wast::token::F64>) -> String {
    match p {
        NanPattern::CanonicalNan => "nanc".into(),
        NanPattern::ArithmeticNan => "nana".into(),
        NanPattern::Value(f) => format!("{:x}", f.bits),
    }
}

fn lanes<const N: usize, T: Copy>(v: [T; N], bytes: impl Fn(T) -> Vec<u8>) -> String {
    let le: Vec<u8> = v.iter().flat_map(|&l| bytes(l)).collect();
    format!("v128:{:x}", u128::from_le_bytes(le.try_into().unwrap()))
}

fn ret(r: &WastRetCore) -> String {
    match r {
        WastRetCore::I32(v) => format!("i32:{:x}", *v as u32),
        WastRetCore::I64(v) => format!("i64:{:x}", *v as u64),
        WastRetCore::F32(p) => format!("f32:{}", nan32(p)),
        WastRetCore::F64(p) => format!("f64:{}", nan64(p)),
        WastRetCore::V128(p) => match p {
            V128Pattern::I8x16(v) => lanes(*v, |l| l.to_le_bytes().to_vec()),
            V128Pattern::I16x8(v) => lanes(*v, |l| l.to_le_bytes().to_vec()),
            V128Pattern::I32x4(v) => lanes(*v, |l| l.to_le_bytes().to_vec()),
            V128Pattern::I64x2(v) => lanes(*v, |l| l.to_le_bytes().to_vec()),
            V128Pattern::F32x4(v) => {
                format!(
                    "v128f32:{}",
                    v.iter().map(nan32).collect::<Vec<_>>().join(",")
                )
            }
            V128Pattern::F64x2(v) => {
                format!(
                    "v128f64:{}",
                    v.iter().map(nan64).collect::<Vec<_>>().join(",")
                )
            }
        },
        WastRetCore::RefNull(_) => "null".into(),
        WastRetCore::RefExtern(Some(n)) => format!("extern:{n:x}"),
        WastRetCore::RefExtern(None) => "extern".into(),
        WastRetCore::RefHost(n) => format!("host:{n:x}"),
        WastRetCore::RefFunc(_) => "func".into(),
        WastRetCore::RefAny => "any".into(),
        WastRetCore::RefEq => "eq".into(),
        WastRetCore::RefArray => "array".into(),
        WastRetCore::RefStruct => "struct".into(),
        WastRetCore::RefI31 => "i31".into(),
        WastRetCore::RefI31Shared => "i31shared".into(),
        WastRetCore::Either(v) => v.iter().map(ret).collect::<Vec<_>>().join("/"),
    }
}

/// One `.wast` file's directory, being written.
struct Conv<'a> {
    text: &'a str,
    engine: &'a wasmtime::Engine,
    script: String,
    mods: Vec<u8>,
    /// The valid modules Wasmtime accepts, for the component.
    valid: Vec<(usize, Vec<u8>)>,
    modules: usize,
    instances: usize,
    defs: HashMap<String, usize>,
    last_def: Option<usize>,
    names: HashMap<String, usize>,
    current: Option<usize>,
    /// Directives neither engine here can run: text-format errors, threads, components.
    skipped: usize,
}

impl Conv<'_> {
    fn line(&self, span: wast::token::Span) -> usize {
        span.linecol_in(self.text).0 + 1
    }

    /// Module `M`'s binary in `mods.bin`, and what Wasmtime's compiler says of it.
    fn module(&mut self, bytes: Vec<u8>, valid: bool) -> usize {
        let m = self.modules;
        self.modules += 1;
        let _ = writeln!(self.script, "bin {m} {} {}", self.mods.len(), bytes.len());
        self.mods.extend_from_slice(&bytes);
        if valid {
            let _ = writeln!(self.script, "need {m} {}", needs(&bytes));
            let _ = writeln!(self.script, "imports {m} {}", imports(&bytes));
            match self.engine.precompile_module(&bytes) {
                Ok(_) => match in_component(&bytes) {
                    Ok(()) => self.valid.push((m, bytes)),
                    Err(why) => {
                        let _ = writeln!(self.script, "aotharness {m} {why}");
                    }
                },
                Err(e) => {
                    let why = format!("{e:#}").replace('\n', " ");
                    let _ = writeln!(self.script, "aotrefused {m} {why}");
                }
            }
        }
        m
    }

    /// Whether Wasmtime's compiler refuses `bytes` (an invalid or malformed module).
    fn host_refuses(&self, bytes: &[u8]) -> &'static str {
        if self.engine.precompile_module(bytes).is_err() {
            "ok"
        } else {
            "wrong"
        }
    }

    fn instance(&mut self, line: usize, m: usize, name: Option<wast::token::Id>) {
        let i = self.instances;
        self.instances += 1;
        let _ = writeln!(self.script, "inst {line} {i} {m}");
        if let Some(n) = name {
            self.names.insert(n.name().into(), i);
        }
        self.current = Some(i);
    }

    fn inst_of(&self, id: Option<wast::token::Id>) -> Option<usize> {
        match id {
            Some(id) => self.names.get(id.name()).copied(),
            None => self.current,
        }
    }

    fn action(&self, exec: &WastExecute) -> Option<String> {
        match exec {
            WastExecute::Invoke(inv) => {
                let mut s = format!(
                    "c {} {}",
                    self.inst_of(inv.module)?,
                    hex(inv.name.as_bytes())
                );
                for a in &inv.args {
                    s.push(' ');
                    s.push_str(&arg(a)?);
                }
                Some(s)
            }
            WastExecute::Get { module, global, .. } => Some(format!(
                "g {} {}",
                self.inst_of(*module)?,
                hex(global.as_bytes())
            )),
            WastExecute::Wat(_) => None,
        }
    }

    /// Writes `cmd line action`, or counts it as skipped.
    fn act(&mut self, cmd: &str, line: usize, exec: &WastExecute, tail: &str) {
        match self.action(exec) {
            Some(a) => {
                let _ = writeln!(self.script, "{cmd} {line} {a}{tail}");
            }
            None => self.skipped += 1,
        }
    }

    fn directive(&mut self, d: WastDirective) -> Result {
        let line = self.line(d.span());
        let malformed = matches!(d, WastDirective::AssertMalformed { .. });
        match d {
            WastDirective::Module(mut q) => {
                let name = q.name();
                if matches!(
                    q,
                    QuoteWat::QuoteComponent(..) | QuoteWat::Wat(Wat::Component(_))
                ) {
                    self.skipped += 1;
                    return Ok(());
                }
                let bytes = q.encode().map_err(|e| format!("line {line}: {e}"))?;
                let m = self.module(bytes, true);
                self.instance(line, m, name);
            }
            WastDirective::ModuleDefinition(mut q) => {
                let name = q.name();
                let bytes = q.encode().map_err(|e| format!("line {line}: {e}"))?;
                let m = self.module(bytes, true);
                if let Some(n) = name {
                    self.defs.insert(n.name().into(), m);
                }
                self.last_def = Some(m);
            }
            WastDirective::ModuleInstance {
                instance, module, ..
            } => {
                let m = match module {
                    Some(id) => self.defs.get(id.name()).copied(),
                    None => self.last_def,
                };
                match m {
                    Some(m) => self.instance(line, m, instance),
                    None => self.skipped += 1,
                }
            }
            WastDirective::AssertMalformed { mut module, .. }
            | WastDirective::AssertInvalid { mut module, .. } => {
                // A malformed text (`module quote`) is the text parser's test, not an engine's.
                let text = malformed && matches!(module, QuoteWat::QuoteModule(..));
                if text
                    || matches!(
                        module,
                        QuoteWat::QuoteComponent(..) | QuoteWat::Wat(Wat::Component(_))
                    )
                {
                    self.skipped += 1;
                    return Ok(());
                }
                match module.encode() {
                    Ok(bytes) => {
                        let verdict = self.host_refuses(&bytes);
                        let m = self.module(bytes, false);
                        let _ = writeln!(self.script, "invalid {line} {m} {verdict}");
                    }
                    // Refused by the text parser already.
                    Err(_) => self.skipped += 1,
                }
            }
            WastDirective::Register { name, module, .. } => match self.inst_of(module) {
                Some(i) => {
                    let _ = writeln!(self.script, "reg {line} {i} {}", hex(name.as_bytes()));
                }
                None => self.skipped += 1,
            },
            WastDirective::Invoke(inv) => self.act("do", line, &WastExecute::Invoke(inv), ""),
            WastDirective::AssertTrap { exec, .. } => match exec {
                WastExecute::Wat(mut w) => {
                    let bytes = w.encode().map_err(|e| format!("line {line}: {e}"))?;
                    let m = self.module(bytes, true);
                    let _ = writeln!(self.script, "trapinst {line} {m}");
                }
                exec => self.act("trap", line, &exec, ""),
            },
            WastDirective::AssertReturn { exec, results, .. } => {
                let r: Vec<String> = results
                    .iter()
                    .filter_map(|r| match r {
                        WastRet::Core(r) => Some(ret(r)),
                        #[allow(unreachable_patterns)]
                        _ => None,
                    })
                    .collect();
                if r.len() != results.len() {
                    self.skipped += 1;
                } else {
                    self.act("ret", line, &exec, &format!(" = {}", r.join(" ")));
                }
            }
            WastDirective::AssertExhaustion { call, .. } => {
                self.act("exh", line, &WastExecute::Invoke(call), "")
            }
            WastDirective::AssertException { exec, .. } => self.act("exc", line, &exec, ""),
            WastDirective::AssertUnlinkable { mut module, .. } => {
                let bytes = module.encode().map_err(|e| format!("line {line}: {e}"))?;
                let m = self.module(bytes, true);
                let _ = writeln!(self.script, "unlink {line} {m}");
            }
            // Custom sections' and annotations' tests, threads and stack switching: no engine
            // here reads them or has them.
            _ => self.skipped += 1,
        }
        Ok(())
    }
}

/// One file converted: its directory's name, its modules, its bytes on the guest.
struct Converted {
    name: String,
    modules: usize,
    bytes: u64,
}

fn convert(
    suite: &Path,
    rel: &str,
    out: &Path,
    engine: &wasmtime::Engine,
) -> Result<Option<Converted>> {
    let text = fs::read_to_string(suite.join(rel)).map_err(|e| format!("{rel}: {e}"))?;
    // `names.wast` has names that read right to left, on purpose.
    let mut lexer = wast::lexer::Lexer::new(&text);
    lexer.allow_confusing_unicode(true);
    let buf = ParseBuffer::new_with_lexer(lexer).map_err(|e| format!("{rel}: {e}"))?;
    let wast: Wast = match parser::parse(&buf) {
        Ok(w) => w,
        // Text this parser no longer reads (the legacy exceptions' `try`): not converted, and
        // the report says so.
        Err(e) => {
            let e = e.to_string();
            println!(
                "spec: {rel}: not converted: {}",
                e.lines().next().unwrap_or("")
            );
            return Ok(None);
        }
    };
    let stem = Path::new(rel)
        .file_stem()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let name = format!("{}-{stem}", group(rel));
    let mut c = Conv {
        text: &text,
        engine,
        script: format!("file {rel}\n"),
        mods: Vec::new(),
        valid: Vec::new(),
        modules: 0,
        instances: 0,
        defs: HashMap::new(),
        last_def: None,
        names: HashMap::new(),
        current: None,
        skipped: 0,
    };
    for d in wast.directives {
        c.directive(d).map_err(|e| format!("{rel}: {e}"))?;
    }
    let _ = writeln!(c.script, "skipped {}", c.skipped);
    let dir = out.join(&name);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    fs::write(dir.join("script"), &c.script).map_err(|e| e.to_string())?;
    fs::write(dir.join("mods.bin"), &c.mods).map_err(|e| e.to_string())?;
    let mut bytes = (c.script.len() + c.mods.len()) as u64;
    if !c.valid.is_empty() {
        let mut comp = wasm_encoder::Component::new();
        for (_, m) in &c.valid {
            comp.section(&wasm_encoder::RawSection {
                id: wasm_encoder::ComponentSectionId::CoreModule.into(),
                data: m,
            });
        }
        let mut exports = wasm_encoder::ComponentExportSection::new();
        for (k, (m, _)) in c.valid.iter().enumerate() {
            exports.export(
                format!("m{m}"),
                wasm_encoder::ComponentExportKind::Module,
                k as u32,
                None,
            );
        }
        comp.section(&exports);
        let aot =
            aotc::make(&comp.finish(), &aotc::dev_key()?).map_err(|e| format!("{rel}: {e}"))?;
        bytes += aot.len() as u64;
        fs::write(dir.join("all.aot"), aot).map_err(|e| e.to_string())?;
    }
    Ok(Some(Converted {
        name,
        modules: c.modules,
        bytes,
    }))
}

/// Every file converted into `tree`'s `usr/local/share/spec`, with `index` listing them.
pub fn install(tree: &Path) -> Result {
    let suite = testsuite()?;
    let out = tree.join(GUEST_DIR.trim_start_matches('/'));
    let _ = fs::remove_dir_all(&out);
    fs::create_dir_all(&out).map_err(|e| e.to_string())?;
    let engine = aotc::engine()?;
    let only = std::env::var("SPEC_ONLY").ok();
    let mut index = String::new();
    let (mut modules, mut bytes, mut count) = (0, 0, 0);
    for rel in files(&suite)? {
        if only.as_ref().is_some_and(|o| !rel.contains(o.as_str())) {
            continue;
        }
        let Some(c) = convert(&suite, &rel, &out, &engine)? else {
            continue;
        };
        let _ = writeln!(index, "{} {}", group(&rel), c.name);
        modules += c.modules;
        bytes += c.bytes;
        count += 1;
    }
    fs::write(out.join("index"), index).map_err(|e| e.to_string())?;
    println!(
        "spec: {count} files, {modules} modules, {:.1} MB for the guest (testsuite {})",
        bytes as f64 / 1e6,
        &TESTSUITE[..7]
    );
    Ok(())
}

/// Whether the disk being made carries the tests (`cargo xtask spec` only: 41 MB).
static WANTED: AtomicBool = AtomicBool::new(false);

pub fn wanted() -> bool {
    WANTED.load(Ordering::Relaxed)
}

/// Failures known and explained: (engine, `file:line`, why).
const EXCEPTIONS: &[(&str, &str, &str)] = &[
    // The threads proposal's tests predate multi-memory and reference types: these "invalid"
    // modules (two memories, two tables) are valid WebAssembly 3.0.
    ("wasmi", "threads-memory:14", STALE),
    ("wasmi", "threads-memory:15", STALE),
    ("aot", "threads-memory:14", STALE),
    ("aot", "threads-memory:15", STALE),
    ("wasmi", "threads-imports:309", STALE),
    ("wasmi", "threads-imports:313", STALE),
    ("wasmi", "threads-imports:317", STALE),
    ("wasmi", "threads-imports:404", STALE),
    ("wasmi", "threads-imports:408", STALE),
    ("wasmi", "threads-imports:412", STALE),
    ("aot", "threads-imports:309", STALE),
    ("aot", "threads-imports:313", STALE),
    ("aot", "threads-imports:317", STALE),
    ("aot", "threads-imports:404", STALE),
    ("aot", "threads-imports:408", STALE),
    ("aot", "threads-imports:412", STALE),
    // ADR-39: a program takes at most a quarter of the programs' RAM, 51 MiB of QEMU's 256 MiB;
    // this test grows a memory to 50 MiB beside what `/bin/aot` holds. A failed `memory.grow`
    // (-1) is allowed by the specification; the next line then sees the old size.
    ("aot", "memory64-memory_grow64:45", SHARE),
    ("wasmi", "memory64-memory_grow64:45", SHARE),
    ("wasmi", "memory64-memory_grow64:46", SHARE),
    ("aot", "memory64-memory_grow64:46", SHARE),
];
const STALE: &str = "older than WebAssembly 3.0: valid now";
const SHARE: &str = "a program's share of RAM (ADR-39)";

/// One engine's results, added up.
#[derive(Default, Clone, Copy)]
struct Count {
    pass: usize,
    fail: usize,
    /// Of `fail`, those in `EXCEPTIONS`.
    expected: usize,
    refused: usize,
    notrun: usize,
    skipped: usize,
    files: usize,
}

impl Count {
    fn add(&mut self, line: &str) {
        let n = |k: &str| {
            line.split(' ')
                .find_map(|w| w.strip_prefix(k))
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(0)
        };
        self.pass += n("pass=");
        self.fail += n("fail=");
        self.refused += n("refused=");
        self.notrun += n("notrun=");
        self.skipped += n("skipped=");
        self.files += 1;
    }

    fn cell(&self) -> String {
        let fail = match self.expected {
            0 => self.fail.to_string(),
            e => format!("{} ({e} expected)", self.fail),
        };
        format!(
            "{} / {fail} / {} / {} / {}",
            self.pass, self.refused, self.notrun, self.skipped
        )
    }
}

const ENGINES: [&str; 2] = ["wasmi", "aot"];

/// Every file on both engines, over SSH; a table by proposal. Fails on a failure that is not
/// in `EXCEPTIONS`, or on a file whose run did not end.
fn suite() -> Result {
    let (_, index) = ssh_run(
        &["root@127.0.0.1", &format!("cat {GUEST_DIR}/index")],
        &[],
        None,
    )?;
    let start = std::time::Instant::now();
    let mut table: std::collections::BTreeMap<String, [Count; 2]> = Default::default();
    let mut unexpected = Vec::new();
    let mut unended = Vec::new();
    // ssh adds its own line ("Connection to ... closed") when seOS's sshd ends the session.
    let index: Vec<&str> = index
        .lines()
        .filter(|l| !l.starts_with("Connection to "))
        .collect();
    for line in &index {
        let Some((group, name)) = line.trim().split_once(' ') else {
            continue;
        };
        let dir = format!("{GUEST_DIR}/{name}");
        let cmd = format!("wasm --spec {dir}; echo @@engine aot; aot --spec {dir}");
        let (_, out) = ssh_run(&["root@127.0.0.1", &cmd], &[], None)?;
        let mut engine = 0;
        let mut ended = [false; 2];
        for l in out.lines() {
            if l.starts_with("@@engine aot") {
                engine = 1;
            } else if let Some(rest) = l.strip_prefix("@@spec ") {
                table.entry(group.into()).or_default()[engine].add(rest);
                ended[engine] = true;
            } else if let Some(rest) = l.strip_prefix("@@fail ") {
                let at = rest.split(": ").next().unwrap_or("");
                match EXCEPTIONS
                    .iter()
                    .find(|(e, a, _)| *e == ENGINES[engine] && *a == at)
                {
                    Some((_, _, why)) => {
                        println!("spec: {} expected failure {rest} ({why})", ENGINES[engine]);
                        table.entry(group.into()).or_default()[engine].expected += 1;
                    }
                    None => {
                        println!("spec: {} FAIL {rest}", ENGINES[engine]);
                        unexpected.push(format!("{} {at}", ENGINES[engine]));
                    }
                }
            } else if let Some(rest) = l.strip_prefix("@@refused ") {
                println!("spec: {} refused {rest}", ENGINES[engine]);
            } else if !l.trim().is_empty() && !l.starts_with("Connection to ") {
                println!("spec: {} {name}: {l}", ENGINES[engine]);
            }
        }
        for (e, done) in ended.iter().enumerate() {
            if !done {
                unended.push(format!("{} {name}", ENGINES[e]));
            }
        }
    }
    println!("\nspec: by proposal; each engine: passed / failed / refused / not run / skipped");
    println!("| Proposal | wasmi | Wasmtime (aot) |\n|---|---|---|");
    let mut total = [Count::default(); 2];
    for (g, c) in &table {
        println!("| {g} | {} | {} |", c[0].cell(), c[1].cell());
        for e in 0..2 {
            let t = &mut total[e];
            t.pass += c[e].pass;
            t.fail += c[e].fail;
            t.expected += c[e].expected;
            t.refused += c[e].refused;
            t.notrun += c[e].notrun;
            t.skipped += c[e].skipped;
            t.files += c[e].files;
        }
    }
    println!("| all | {} | {} |", total[0].cell(), total[1].cell());
    println!(
        "spec: {} files in {:.0} s (testsuite {})",
        index.len(),
        start.elapsed().as_secs_f64(),
        &TESTSUITE[..7]
    );
    // `SPEC_DEBUG=command`: run on the guest afterwards, its output shown.
    if let Ok(cmd) = std::env::var("SPEC_DEBUG") {
        let (_, out) = ssh_run(&["root@127.0.0.1", &cmd], &[], None)?;
        println!("spec: SPEC_DEBUG:\n{out}");
    }
    if !unended.is_empty() {
        return Err(format!("spec: these runs did not end: {unended:?}"));
    }
    if unexpected.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "spec: {} failures: {:?}",
            unexpected.len(),
            unexpected
        ))
    }
}

/// `cargo xtask spec`: the headless QEMU build with the tests on its disk, and `suite`.
pub fn quick() -> Result {
    HEADLESS.store(true, Ordering::Relaxed);
    WANTED.store(true, Ordering::Relaxed);
    super::SESSION_SECS.fetch_max(3600, Ordering::Relaxed);
    let r = build(Platform::Qemu, false, false).and_then(|loader| {
        disk_image(&qemu_disk(), None)?;
        boot(
            "spec",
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
                Step::Do(&suite),
                Step::Send("echo @@console\r"),
                Step::Expect("@@console"),
                Step::Expect("> "),
                Step::Send("shutdown\r"),
                Step::Expect("Powering off."),
                Step::Off,
            ],
        )
    });
    HEADLESS.store(false, Ordering::Relaxed);
    r.map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wasm(text: &str) -> Vec<u8> {
        let buf = ParseBuffer::new(text).unwrap();
        parser::parse::<Wat>(&buf).unwrap().encode().unwrap()
    }

    #[test]
    fn groups() {
        assert_eq!(group("i32.wast"), "core");
        assert_eq!(group("f64.wast"), "core");
        assert_eq!(group("address0.wast"), "multi-memory");
        assert_eq!(group("memory-multi.wast"), "multi-memory");
        assert_eq!(group("i31.wast"), "gc");
        assert_eq!(group("binary-leb128.wast"), "core");
        assert_eq!(group("load64.wast"), "memory64");
        assert_eq!(group("memory64-imports.wast"), "memory64");
        assert_eq!(group("f64_cmp.wast"), "core");
        assert_eq!(group("i64.wast"), "core");
        assert_eq!(group("simd_lane.wast"), "simd");
        assert_eq!(group("i8x16_relaxed_swizzle.wast"), "relaxed-simd");
        assert_eq!(group("return_call.wast"), "tail-call");
        assert_eq!(group("proposals/threads/atomic.wast"), "threads");
        assert_eq!(group("legacy/throw.wast"), "legacy-exceptions");
    }

    #[test]
    fn module_needs() {
        assert_eq!(
            needs(&wasm("(module (func (result i32) i32.const 1))")),
            "-"
        );
        let simd = wasm("(module (func (result v128) v128.const i32x4 1 2 3 4))");
        assert!(needs(&simd).split(',').any(|p| p == "simd"));
        let mem64 = wasm("(module (memory i64 1))");
        assert!(needs(&mem64).split(',').any(|p| p == "memory64"));
        let externref = wasm("(module (table 1 externref))");
        assert!(needs(&externref).split(',').any(|p| p == "gc-types"));
        assert_eq!(
            imports(&wasm(
                r#"(module (import "a b" "f" (func)) (import "a b" "g" (func)))"#
            )),
            "x612062"
        );
    }

    #[test]
    fn values() {
        let one = WastRetCore::I32(-1);
        assert_eq!(ret(&one), "i32:ffffffff");
        let either = WastRetCore::Either(vec![WastRetCore::I32(1), WastRetCore::I32(2)]);
        assert_eq!(ret(&either), "i32:1/i32:2");
        assert_eq!(hex(b""), "x");
    }
}
