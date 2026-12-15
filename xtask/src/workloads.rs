//! real WebAssembly software on seOS (`cargo xtask workloads`, ADR-66).
//!
//! Each program is built from its released sources, unchanged (compiler options only, and
//! `examples/wasm-workloads/c/wasi-shim.c` for what wasi-libc lacks), for `wasm32-wasip1` and
//! for the Mac. On the Mac, Wasmtime 51's command line runs each one first: its output is the
//! reference. On seOS each runs on both engines, and `cmp` compares every output, byte for
//! byte. The times are seOS's `time`, the Mac's for the reference, and the native build's.
//!
//! The tools and sources are downloaded once into `target/workloads/src`, each checked
//! against its SHA-256.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use super::{
    HEADLESS, Platform, Result, Step, aotc, boot, build, disk_image, qemu_disk, root, sh,
    ssh_authorize_step, ssh_run, wasi,
};

/// Where the guest has them.
pub const GUEST_DIR: &str = "/usr/local/share/workloads";

/// (file name, URL, SHA-256): the tools and the sources.
const DOWNLOADS: &[(&str, &str, &str)] = &[
    (
        "wasi-sdk-34.0-arm64-macos.tar.gz",
        "https://github.com/WebAssembly/wasi-sdk/releases/download/wasi-sdk-34/wasi-sdk-34.0-arm64-macos.tar.gz",
        "9c59398106b417f8f14913380fdf0097a8cc0ff4af9eb3ce0065a859e88d49e9",
    ),
    (
        "wasmtime-v51.0.0-aarch64-macos.tar.xz",
        "https://github.com/bytecodealliance/wasmtime/releases/download/v51.0.0/wasmtime-v51.0.0-aarch64-macos.tar.xz",
        "61dd882b44bcf854b301518781f407b9f6db4c6bd157a55f8f44b1f1357f93dc",
    ),
    (
        "zstd-1.6.0.tar.gz",
        "https://github.com/meta/zstd/releases/download/v1.6.0/zstd-1.6.0.tar.gz",
        "2ba599ae2a257976278e7e71e998433a387bfd18aa7b78678229fd5d84f5e9b8",
    ),
    (
        "v1.2.1.tar.gz",
        "https://github.com/google/brotli/archive/refs/tags/v1.2.1.tar.gz",
        "98d35d11a78dc453aebb7d10c3748f3f73ff78c8267c0dc697b8631f67bf7e8f",
    ),
    (
        "xz-5.8.5.tar.gz",
        "https://github.com/tukaani-project/xz/releases/download/v5.8.5/xz-5.8.5.tar.gz",
        "7393bd41ebac79c9817547f27b599a55db5574978f5902453f5a9e6665fec789",
    ),
    (
        "lua-5.4.8.tar.gz",
        "https://www.lua.org/ftp/lua-5.4.8.tar.gz",
        "4f18ddae154e793e46eeab727c59ef1c0c0c2b744e7b94219710d76f530629ae",
    ),
    (
        "json.hpp",
        "https://github.com/nlohmann/json/releases/download/v3.12.0/json.hpp",
        "aaf127c04cb31c406e5b04a63f1ae89369fccde6d8fa7cdda1ed4f32dfc5de63",
    ),
    (
        "python-3.15.2-wasi_sdk-33.zip",
        "https://github.com/brettcannon/cpython-wasi-build/releases/download/v3.15.2/python-3.15.2-wasi_sdk-33.zip",
        "b8a63559c56760bbdc310dedb74fd69d10bcbafae26b705bea0ad353ad256888",
    ),
    (
        "mnist-12.onnx",
        "https://github.com/onnx/models/raw/main/validated/vision/classification/mnist/model/mnist-12.onnx",
        "5c688690f8bacf667d4c2074af5ad0646ca328d7ab03eccf944a65b320171bdd",
    ),
];

/// One run of a program: its arguments, with `{in}`, `{out}` and `{py}` for its directories
/// (`/in`, `/out`, `/` on WebAssembly), and the files it writes in `{out}`.
struct Run {
    args: &'static str,
    outputs: &'static [&'static str],
}

/// A program: the `.wasm` it is, what it needs, and its runs (in one output directory, in
/// order: a decompression reads what the compression wrote).
struct Prog {
    name: &'static str,
    what: &'static str,
    /// Why `wasmi` cannot take it (words of the message), if it cannot: `run` must hand it to
    /// `/bin/aot` (ADR-67), which gives the same bytes.
    wasmi_hands_over: Option<&'static str>,
    memory_mib: u32,
    /// Whether the native build must write the same bytes: not CPython (the Mac's is another
    /// version), nor floating point through libm or SIMD kernels (`image`, `tract`), where the
    /// last bits follow the Mac's libm and NEON's order of sums.
    same_native: bool,
    runs: &'static [Run],
}

const PROGS: &[Prog] = &[
    Prog {
        name: "zstd",
        what: "zstd 1.6.0 (C, BSD): its command line",
        wasmi_hands_over: None,
        memory_mib: 64,
        same_native: true,
        runs: &[
            Run {
                args: "-q -3 -f {in}/text.bin -o {out}/text.zst",
                outputs: &["text.zst"],
            },
            Run {
                args: "-q -d -f {out}/text.zst -o {out}/text.unzst",
                outputs: &["text.unzst"],
            },
        ],
    },
    Prog {
        name: "brotli",
        what: "brotli 1.2.1 (C, MIT): its command line",
        wasmi_hands_over: None,
        memory_mib: 64,
        same_native: true,
        runs: &[
            Run {
                args: "-q 9 -f -o {out}/text.br {in}/text.bin",
                outputs: &["text.br"],
            },
            Run {
                args: "-d -f -o {out}/text.unbr {out}/text.br",
                outputs: &["text.unbr"],
            },
        ],
    },
    Prog {
        name: "xzpipe",
        what: "liblzma of xz 5.8.5 (C, 0BSD), with a small driver (xz's command line needs signals)",
        wasmi_hands_over: None,
        memory_mib: 128,
        same_native: true,
        runs: &[
            Run {
                args: "-z {in}/text.bin {out}/text.xz",
                outputs: &["text.xz"],
            },
            Run {
                args: "-d {out}/text.xz {out}/text.unxz",
                outputs: &["text.unxz"],
            },
        ],
    },
    Prog {
        name: "lua",
        what: "Lua 5.4.8 (C, MIT): errors through setjmp/longjmp, WebAssembly exceptions",
        wasmi_hands_over: Some("exception"),
        memory_mib: 64,
        same_native: true,
        runs: &[Run {
            args: "{in}/bench.lua {in}/text.bin",
            outputs: &[],
        }],
    },
    Prog {
        name: "python",
        what: "CPython 3.15.2, the official WASI build (C, PSF)",
        wasmi_hands_over: None,
        memory_mib: 96,
        same_native: false,
        runs: &[Run {
            args: "{py}/bench.py {py}/text.bin",
            outputs: &[],
        }],
    },
    Prog {
        name: "imgproc",
        what: "Rust's `image` crate, built with SIMD: resize, blur, sharpen, PNG",
        wasmi_hands_over: None,
        memory_mib: 64,
        same_native: false,
        runs: &[Run {
            args: "{in}/image.png {out}/small.png",
            outputs: &["small.png"],
        }],
    },
    Prog {
        name: "infer",
        what: "tract 0.21 (Rust): MNIST's ONNX model, 300 inferences",
        wasmi_hands_over: None,
        memory_mib: 64,
        same_native: false,
        runs: &[Run {
            args: "{in}/mnist-12.onnx 300",
            outputs: &[],
        }],
    },
    Prog {
        name: "crypto",
        what: "RustCrypto: SHA-2, SHA-3, BLAKE2, AES-GCM, ChaCha20-Poly1305, Ed25519",
        wasmi_hands_over: None,
        memory_mib: 64,
        same_native: true,
        runs: &[Run {
            args: "{in}/text.bin",
            outputs: &[],
        }],
    },
    Prog {
        name: "jsonrt",
        what: "nlohmann/json 3.12.0 (C++, MIT) with C++ exceptions (wasi-sdk 34)",
        wasmi_hands_over: Some("exception"),
        memory_mib: 64,
        same_native: true,
        runs: &[Run {
            args: "20000 {out}/records.json",
            outputs: &["records.json"],
        }],
    },
    Prog {
        name: "gowork",
        what: "Go's standard library with TinyGo: regexp, sort, SHA-256, JSON, gzip",
        wasmi_hands_over: None,
        memory_mib: 64,
        same_native: true,
        runs: &[Run {
            args: "{in}/text.bin",
            outputs: &[],
        }],
    },
];

/// The input text's size: enough to measure, little enough for the interpreter.
const TEXT_BYTES: usize = 2 << 20;

pub fn dir() -> PathBuf {
    root().join("target/workloads")
}

fn src() -> PathBuf {
    dir().join("src")
}

fn examples() -> PathBuf {
    root().join("examples/wasm-workloads")
}

/// A download, fetched once and checked.
fn get(name: &str) -> Result<PathBuf> {
    let (_, url, sum) = DOWNLOADS
        .iter()
        .find(|d| d.0 == name)
        .ok_or(format!("{name}: not a known download"))?;
    wasi::fetch(url, sum, &src())
}

/// `archive` unpacked into `src()` once (`made` is what it makes).
fn unpack(archive: &str, made: &str) -> Result<PathBuf> {
    let to = src().join(made);
    if !to.exists() {
        let file = get(archive)?;
        let flag = if archive.ends_with(".xz") {
            "xJf"
        } else {
            "xzf"
        };
        sh(Command::new("tar")
            .arg(flag)
            .arg(&file)
            .arg("-C")
            .arg(src()))?;
    }
    Ok(to)
}

fn sdk() -> Result<PathBuf> {
    unpack(
        "wasi-sdk-34.0-arm64-macos.tar.gz",
        "wasi-sdk-34.0-arm64-macos",
    )
}

fn wasmtime_cli() -> Result<PathBuf> {
    Ok(unpack(
        "wasmtime-v51.0.0-aarch64-macos.tar.xz",
        "wasmtime-v51.0.0-aarch64-macos",
    )?
    .join("wasmtime"))
}

/// wasi-sdk's clang (or clang++) for `wasm32-wasip1`, with the emulations of wasi-libc the
/// programs use.
fn wasm_cc(cxx: bool) -> Result<Command> {
    let sdk = sdk()?;
    let mut c = Command::new(sdk.join(if cxx { "bin/clang++" } else { "bin/clang" }));
    c.arg("--target=wasm32-wasip1")
        .arg(format!(
            "--sysroot={}",
            sdk.join("share/wasi-sysroot").display()
        ))
        .args([
            "-O2",
            "-D_WASI_EMULATED_SIGNAL",
            "-D_WASI_EMULATED_PROCESS_CLOCKS",
        ]);
    if !cxx {
        // What `wasi-shim.c` adds (owners), declared.
        c.arg("-include").arg(examples().join("c/wasi-shim.h"));
    }
    Ok(c)
}

const WASM_LIBS: &[&str] = &["-lwasi-emulated-signal", "-lwasi-emulated-process-clocks"];

/// The Mac's clang.
fn native_cc(cxx: bool) -> Command {
    let mut c = Command::new(if cxx { "clang++" } else { "clang" });
    c.arg("-O2");
    c
}

/// Builds `<name>.wasm` and the native `<name>` into `out` (`bin/` and `native/`).
fn build_all(out: &Path) -> Result {
    let (bin, native) = (out.join("bin"), out.join("native"));
    for d in [&bin, &native] {
        fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    let shim = examples().join("c/wasi-shim.c");
    let both = |name: &str, f: &dyn Fn(Command, &Path, bool) -> Result| -> Result {
        let wasm = bin.join(format!("{name}.wasm"));
        if !wasm.exists() {
            println!("workloads: building {name}");
            f(wasm_cc(name == "jsonrt")?, &wasm, true)?;
        }
        let nat = native.join(name);
        if !nat.exists() {
            f(native_cc(name == "jsonrt"), &nat, false)?;
        }
        Ok(())
    };
    // zstd: its library and command line, without the benchmark and dictionary builder.
    let z = unpack("zstd-1.6.0.tar.gz", "zstd-1.6.0")?;
    both("zstd", &|mut c, o, wasm| {
        c.args(["-O3", "-DZSTD_NOBENCH", "-DZSTD_NODICT", "-DZSTD_NOTRACE"])
            .arg("-DZSTD_LEGACY_SUPPORT=0")
            .arg(format!("-I{}", z.join("lib").display()))
            .arg(format!("-I{}", z.join("lib/common").display()));
        if wasm {
            // zstd sees no POSIX in WASI: unistd.h by hand.
            c.args(["-include", "unistd.h"]).arg(&shim);
        }
        for d in ["lib/common", "lib/compress", "lib/decompress", "programs"] {
            for f in c_files(&z.join(d))? {
                let n = f.file_name().unwrap().to_string_lossy().to_string();
                if ![
                    "benchzstd.c",
                    "benchfn.c",
                    "dibio.c",
                    "datagen.c",
                    "lorem.c",
                ]
                .contains(&n.as_str())
                {
                    c.arg(f);
                }
            }
        }
        // The native build: the decompressor's assembly is for x86 only; plain C on arm64.
        c.arg("-o").arg(o);
        if wasm {
            c.args(WASM_LIBS);
        }
        sh(&mut c)
    })?;
    let b = unpack("v1.2.1.tar.gz", "brotli-1.2.1")?.join("c");
    both("brotli", &|mut c, o, wasm| {
        c.arg("-O3")
            .arg(format!("-I{}", b.join("include").display()));
        for d in ["common", "dec", "enc"] {
            c.args(c_files(&b.join(d))?);
        }
        c.arg(b.join("tools/brotli.c"));
        if wasm {
            c.arg(&shim);
        }
        c.arg("-lm").arg("-o").arg(o);
        if wasm {
            c.args(WASM_LIBS);
        }
        sh(&mut c)
    })?;
    // xz: liblzma, configured for each target in its own directory.
    let xz = unpack("xz-5.8.5.tar.gz", "xz-5.8.5")?;
    let liblzma = |wasm: bool| -> Result<PathBuf> {
        let dir = src().join(if wasm { "xz-wasm" } else { "xz-native" });
        let lib = dir.join("src/liblzma/.libs/liblzma.a");
        if lib.exists() {
            return Ok(lib);
        }
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let mut cfg = Command::new(xz.join("configure"));
        cfg.current_dir(&dir).args([
            "--disable-threads",
            "--disable-shared",
            "--disable-nls",
            "--disable-xz",
            "--disable-xzdec",
            "--disable-lzmadec",
            "--disable-lzmainfo",
            "--disable-scripts",
            "--disable-doc",
            "--disable-lzma-links",
            "--disable-sandbox",
            "CFLAGS=-O2",
        ]);
        if wasm {
            let sdk = sdk()?;
            cfg.arg("--host=wasm32-wasip1")
                .arg(format!(
                    "CC={} --target=wasm32-wasip1 --sysroot={}",
                    sdk.join("bin/clang").display(),
                    sdk.join("share/wasi-sysroot").display()
                ))
                // The Mac's `ar` writes archives wasm-ld cannot read.
                .arg(format!("AR={}", sdk.join("bin/llvm-ar").display()))
                .arg(format!("RANLIB={}", sdk.join("bin/llvm-ranlib").display()));
        }
        sh(cfg.stdout(std::process::Stdio::null()))?;
        sh(Command::new("make")
            .current_dir(&dir)
            .args(["-j8", "-s"])
            .stdout(std::process::Stdio::null()))?;
        Ok(lib)
    };
    both("xzpipe", &|mut c, o, wasm| {
        c.arg(format!("-I{}", xz.join("src/liblzma/api").display()))
            .arg(examples().join("c/xzpipe.c"))
            .arg(liblzma(wasm)?)
            .arg("-o")
            .arg(o);
        sh(&mut c)
    })?;
    // Lua: errors are setjmp/longjmp, which WebAssembly does with exceptions. No shell
    // (`os.execute` says so) and no temporary names (`os.tmpname` fails), as WASI has none.
    let l = unpack("lua-5.4.8.tar.gz", "lua-5.4.8")?.join("src");
    both("lua", &|mut c, o, wasm| {
        c.arg("-DLUA_COMPAT_5_3");
        if wasm {
            c.args([
                "-Dl_system(cmd)=((cmd)==NULL?0:-1)",
                "-DLUA_TMPNAMBUFSIZE=32",
                "-Dlua_tmpnam(b,e)={e=1;}",
                "-mllvm",
                "-wasm-enable-sjlj",
                "-mllvm",
                "-wasm-use-legacy-eh=false",
            ])
            .arg(&shim);
        } else {
            c.arg("-DLUA_USE_MACOSX");
        }
        for f in c_files(&l)? {
            if !f.ends_with("luac.c") {
                c.arg(f);
            }
        }
        c.arg("-lm").arg("-o").arg(o);
        if wasm {
            c.arg("-lsetjmp").args(WASM_LIBS);
        }
        sh(&mut c)
    })?;
    let json = get("json.hpp")?;
    both("jsonrt", &|mut c, o, wasm| {
        c.arg("-std=c++17")
            .arg(format!("-I{}", json.parent().unwrap().display()))
            .arg(examples().join("cpp/jsonrt.cpp"));
        if wasm {
            c.args([
                "-fwasm-exceptions",
                "-mllvm",
                "-wasm-use-legacy-eh=false",
                "-lunwind",
            ]);
        }
        c.arg("-o").arg(o);
        sh(&mut c)
    })?;
    // Go: TinyGo for WebAssembly, Go itself on the Mac. `-gc=boehm`: TinyGo's default
    // collector rescans the whole heap at each collection, 12 times slower here (11.3 s, 0.96 s).
    let go = examples().join("go");
    if !bin.join("gowork.wasm").exists() {
        println!("workloads: building gowork");
        sh(Command::new("tinygo")
            .current_dir(&go)
            .args([
                "build",
                "-target=wasip1",
                "-opt=2",
                "-no-debug",
                "-gc=boehm",
                "-o",
            ])
            .arg(bin.join("gowork.wasm"))
            .arg("."))
        .map_err(|e| format!("{e} (brew install tinygo)"))?;
    }
    if !native.join("gowork").exists() {
        sh(Command::new("go")
            .current_dir(&go)
            .args(["build", "-o"])
            .arg(native.join("gowork"))
            .arg("."))?;
    }
    // Rust: with SIMD on WebAssembly (`image`, `tract`).
    let rust = ["imgproc", "infer", "crypto"];
    if rust.iter().any(|n| !bin.join(format!("{n}.wasm")).exists()) {
        println!("workloads: building the Rust programs");
        sh(super::cargo()
            .current_dir(examples())
            .env("RUSTFLAGS", "-C target-feature=+simd128")
            .args([
                "build",
                "-q",
                "--release",
                "--target",
                "wasm32-wasip1",
                "--manifest-path",
            ])
            .arg(examples().join("Cargo.toml")))?;
        for n in rust {
            fs::copy(
                examples().join(format!("target/wasm32-wasip1/release/{n}.wasm")),
                bin.join(format!("{n}.wasm")),
            )
            .map_err(|e| format!("{n}.wasm: {e}"))?;
        }
    }
    if rust.iter().any(|n| !native.join(n).exists()) {
        sh(super::cargo()
            .current_dir(examples())
            .args(["build", "-q", "--release", "--manifest-path"])
            .arg(examples().join("Cargo.toml")))?;
        for n in rust {
            fs::copy(
                examples().join(format!("target/release/{n}")),
                native.join(n),
            )
            .map_err(|e| format!("{n}: {e}"))?;
        }
    }
    // CPython: the official WASI build, as released.
    let py = out.join("python");
    if !py.join("python.wasm").exists() {
        let zip = get("python-3.15.2-wasi_sdk-33.zip")?;
        fs::create_dir_all(&py).map_err(|e| e.to_string())?;
        sh(Command::new("unzip")
            .args(["-q", "-o"])
            .arg(&zip)
            .arg("-d")
            .arg(&py))?;
    }
    Ok(())
}

fn c_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut v: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "c"))
        .collect();
    v.sort();
    Ok(v)
}

/// Text that compresses like text: words from syllables, from a fixed seed.
fn text() -> Vec<u8> {
    const SYL: &[&str] = &[
        "ka", "ri", "to", "ne", "su", "mi", "lo", "ar", "en", "is", "ul", "pe", "do", "va", "ch",
        "st", "tr", "on", "an", "or", "el", "ba", "zu", "qu", "ye", "ho", "fi", "gr", "pl", "wo",
    ];
    let mut x: u64 = 49;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let mut out = Vec::with_capacity(TEXT_BYTES + 100);
    let mut col = 0;
    while out.len() < TEXT_BYTES {
        let n = 1 + next() % 4;
        for _ in 0..n {
            out.extend_from_slice(SYL[(next() % SYL.len() as u64) as usize].as_bytes());
        }
        col += n as usize * 2 + 1;
        if col > 70 {
            out.push(b'\n');
            col = 0;
        } else {
            out.push(b' ');
        }
    }
    out.truncate(TEXT_BYTES);
    out
}

/// The inputs: `in/` (and CPython's directory, which is its `/`).
fn inputs(out: &Path) -> Result {
    let input = out.join("in");
    fs::create_dir_all(&input).map_err(|e| e.to_string())?;
    let t = text();
    fs::write(input.join("text.bin"), &t).map_err(|e| e.to_string())?;
    fs::write(out.join("python/text.bin"), &t).map_err(|e| e.to_string())?;
    for s in ["bench.lua", "bench.py"] {
        fs::copy(examples().join("scripts").join(s), input.join(s)).map_err(|e| e.to_string())?;
    }
    fs::copy(
        examples().join("scripts/bench.py"),
        out.join("python/bench.py"),
    )
    .map_err(|e| e.to_string())?;
    fs::copy(get("mnist-12.onnx")?, input.join("mnist-12.onnx")).map_err(|e| e.to_string())?;
    if !input.join("image.png").exists() {
        sh(Command::new(out.join("native/imgproc"))
            .arg("gen")
            .arg(input.join("image.png")))?;
    }
    Ok(())
}

/// A run's arguments for WebAssembly (`/in`, `/out`, `/`) or for the Mac (real paths).
fn args(r: &Run, input: &str, output: &str, py: &str) -> Vec<String> {
    r.args
        .replace("{in}", input)
        .replace("{out}", output)
        .replace("{py}", py)
        .split(' ')
        .map(String::from)
        .collect()
}

/// What the Mac measured of a program: Wasmtime's and the native build's seconds.
#[derive(Default, Clone)]
struct Host {
    wasmtime_s: f64,
    native_s: f64,
}

/// The references: each program on Wasmtime's command line (`ref/<name>/`), timed; then the
/// native build, timed and (`same_native`) compared.
fn references(out: &Path) -> Result<Vec<Host>> {
    let wasmtime = wasmtime_cli()?;
    let mut hosts = Vec::new();
    for p in PROGS {
        let r = out.join("ref").join(p.name);
        let (wo, no) = (
            out.join("work/wasm").join(p.name),
            out.join("work/native").join(p.name),
        );
        for d in [&r, &wo, &no] {
            let _ = fs::remove_dir_all(d);
            fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        let mut host = Host::default();
        for (k, run) in p.runs.iter().enumerate() {
            let mut c = Command::new(&wasmtime);
            c.args(["run", "-W", "exceptions=y"]);
            let module = if p.name == "python" {
                c.arg("--dir")
                    .arg(format!("{}::/", out.join("python").display()));
                out.join("python/python.wasm")
            } else {
                c.arg("--dir")
                    .arg(format!("{}::/in", out.join("in").display()));
                c.arg("--dir").arg(format!("{}::/out", wo.display()));
                out.join(format!("bin/{}.wasm", p.name))
            };
            c.arg(&module).args(args(run, "/in", "/out", ""));
            let t = Instant::now();
            let o = c.output().map_err(|e| format!("wasmtime: {e}"))?;
            host.wasmtime_s += t.elapsed().as_secs_f64();
            if !o.status.success() {
                return Err(format!(
                    "workloads: {} on Wasmtime: {}",
                    p.name,
                    String::from_utf8_lossy(&o.stderr)
                ));
            }
            fs::write(r.join(format!("{k}.stdout")), &o.stdout).map_err(|e| e.to_string())?;
            for f in run.outputs {
                fs::copy(wo.join(f), r.join(f)).map_err(|e| format!("{}: {f}: {e}", p.name))?;
            }
            // Native: the same arguments on real paths.
            let (input, output) = (out.join("in"), no.clone());
            let mut n = if p.name == "python" {
                Command::new("python3")
            } else {
                Command::new(out.join("native").join(p.name))
            };
            let py = out.join("python");
            n.args(args(
                run,
                &input.to_string_lossy(),
                &output.to_string_lossy(),
                &py.to_string_lossy(),
            ));
            let t = Instant::now();
            let no_out = n.output().map_err(|e| format!("{}: {e}", p.name))?;
            host.native_s += t.elapsed().as_secs_f64();
            if p.same_native {
                if no_out.stdout != o.stdout {
                    return Err(format!(
                        "workloads: {}: the native build printed other things than on WebAssembly",
                        p.name
                    ));
                }
                for f in run.outputs {
                    if fs::read(no.join(f)).ok() != fs::read(r.join(f)).ok() {
                        return Err(format!("workloads: {}: native {f} differs", p.name));
                    }
                }
            }
        }
        hosts.push(host);
    }
    Ok(hosts)
}

/// Whether the disk being made carries the programs (`cargo xtask workloads` only).
static WANTED: AtomicBool = AtomicBool::new(false);

pub fn wanted() -> bool {
    WANTED.load(Ordering::Relaxed)
}

/// The programs, inputs and references into `tree` (with each `.wasm`'s signed `.aot`).
pub fn install(tree: &Path) -> Result {
    let out = dir();
    let to = tree.join(GUEST_DIR.trim_start_matches('/'));
    let _ = fs::remove_dir_all(&to);
    for d in ["bin", "in", "ref", "python"] {
        copy_dir(&out.join(d), &to.join(d))?;
    }
    let key = aotc::dev_key()?;
    aotc::sign_dir(&to.join("bin"), &key)?;
    aotc::sign_dir(&to.join("python"), &key)?;
    Ok(())
}

fn copy_dir(from: &Path, to: &Path) -> Result {
    fs::create_dir_all(to).map_err(|e| e.to_string())?;
    for e in fs::read_dir(from).map_err(|e| format!("{}: {e}", from.display()))? {
        let p = e.map_err(|e| e.to_string())?.path();
        let dest = to.join(p.file_name().unwrap());
        if p.is_dir() {
            copy_dir(&p, &dest)?;
        } else {
            fs::copy(&p, &dest).map_err(|e| format!("{}: {e}", p.display()))?;
        }
    }
    Ok(())
}

/// The Mac's measurements, for `suite` (set before the boot).
static HOSTS: std::sync::Mutex<Vec<Host>> = std::sync::Mutex::new(Vec::new());

/// Each program on each engine over SSH: its times, and whether every output is the
/// reference's; a table.
fn suite() -> Result {
    let hosts = HOSTS.lock().unwrap().clone();
    let ssh = |cmd: &str| -> Result<String> {
        let (_, out) = ssh_run(&["root@127.0.0.1", cmd], &[], None)?;
        Ok(out.replace("\r\n", "\n"))
    };
    let mut table = String::from(
        "| Program | .wasm | wasmi | Wasmtime (aot) | Wasmtime on the Mac | Native on the Mac |\n|---|---|---|---|---|---|\n",
    );
    let mut failures = Vec::new();
    // `WORKLOADS_ONLY=a,b`: only these programs.
    let only = std::env::var("WORKLOADS_ONLY").ok();
    for (p, host) in PROGS.iter().zip(&hosts) {
        if only
            .as_ref()
            .is_some_and(|o| !o.split(',').any(|n| n == p.name))
        {
            continue;
        }
        let mut cells = Vec::new();
        for engine in ["wasmi", "aot"] {
            let mut ms = 0.0;
            let mut verdict = String::from("same");
            for (k, run) in p.runs.iter().enumerate() {
                let (module, dirs) = if p.name == "python" {
                    // CPython finds its library from its own path: `/lib` on its `/`.
                    (
                        format!("{GUEST_DIR}/python/python.wasm"),
                        format!("--dir {GUEST_DIR}/python:/ --env PYTHONHOME=/"),
                    )
                } else {
                    (
                        format!("{GUEST_DIR}/bin/{}.wasm", p.name),
                        format!("--dir {GUEST_DIR}/in:/in --dir /root/w:/out"),
                    )
                };
                if k == 0 {
                    ssh("rm -r /root/w; mkdir /root/w")?;
                }
                // The shell's `time` must start the line; it times the rest of it.
                let run_cmd = format!(
                    "time run {}--memory {} --fuel 0 {dirs} {module} {} > /root/w.stdout 2> /root/w.err; echo @@code=$?",
                    // `wasmi` as a user gets it: `run`'s default, which hands over (ADR-67).
                    if engine == "aot" { "--engine aot " } else { "" },
                    p.memory_mib,
                    args(run, "/in", "/out", "").join(" ")
                );
                let mut cmp = format!(
                    "cmp /root/w.stdout {GUEST_DIR}/ref/{}/{k}.stdout && echo @@same=stdout",
                    p.name
                );
                for f in run.outputs {
                    let _ = write!(
                        cmp,
                        "; cmp /root/w/{f} {GUEST_DIR}/ref/{}/{f} && echo @@same={f}",
                        p.name
                    );
                }
                let out = ssh(&run_cmd)? + &ssh(&cmp)?;
                let code = out
                    .lines()
                    .find_map(|l| l.strip_prefix("@@code="))
                    .unwrap_or("?")
                    .trim()
                    .to_string();
                ms += out
                    .lines()
                    .find_map(|l| l.strip_prefix("real "))
                    .and_then(|v| v.trim_end_matches(" ms").parse::<f64>().ok())
                    .unwrap_or(0.0);
                let same = |f: &str| out.lines().any(|l| l == format!("@@same={f}"));
                let handed = engine == "wasmi" && p.wasmi_hands_over.is_some();
                if handed {
                    // Expected: wasmi says why it cannot, and `/bin/aot` runs it instead.
                    let err = ssh("cat /root/w.err")?;
                    let why = p.wasmi_hands_over.unwrap();
                    println!("workloads: {} on wasmi: {}", p.name, err.trim());
                    if !(err.contains(why) && err.contains("runs on /bin/aot")) {
                        failures.push(format!("{} on wasmi: not handed to /bin/aot", p.name));
                        verdict = String::from("not handed over");
                    }
                }
                if code != "0" || !same("stdout") || run.outputs.iter().any(|f| !same(f)) {
                    let err = ssh("cat /root/w.err")?;
                    println!("workloads: {} on {engine}, run {k}: {out}\n{err}", p.name);
                    failures.push(format!("{} on {engine}", p.name));
                    verdict = format!("differs (code {code})");
                }
            }
            println!("workloads: {} on {engine}: {verdict}, {ms:.0} ms", p.name);
            let via = match (engine, p.wasmi_hands_over) {
                ("wasmi", Some(why)) => format!(" (on /bin/aot: {why}s)"),
                _ => String::new(),
            };
            cells.push(if verdict == "same" {
                format!("{:.2} s, same{via}", ms / 1000.0)
            } else {
                verdict
            });
        }
        let size = fs::metadata(if p.name == "python" {
            dir().join("python/python.wasm")
        } else {
            dir().join(format!("bin/{}.wasm", p.name))
        })
        .map(|m| m.len())
        .unwrap_or(0);
        let _ = writeln!(
            table,
            "| {} | {:.1} MB | {} | {} | {:.2} s | {:.2} s |",
            p.name,
            size as f64 / 1e6,
            cells[0],
            cells[1],
            host.wasmtime_s,
            host.native_s
        );
    }
    println!(
        "\nworkloads: what each wrote is compared with Wasmtime's on the Mac, byte for byte\n{table}"
    );
    // `WORKLOADS_DEBUG=command ;; command`: each run on the guest afterwards (its own
    // session: `time` must start a line), its output shown.
    if let Ok(cmds) = std::env::var("WORKLOADS_DEBUG") {
        for cmd in cmds.split(" ;; ") {
            println!("workloads: WORKLOADS_DEBUG {cmd}:\n{}", ssh(cmd)?);
        }
    }
    for p in PROGS {
        println!("workloads: {}: {}", p.name, p.what);
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(format!("workloads: {failures:?}"))
    }
}

/// `cargo xtask workloads`: builds and measures on the Mac, then the headless QEMU build (1 GiB
/// of RAM: CPython and tract want more than a program's share of 256 MiB, ADR-39) runs them.
pub fn quick() -> Result {
    let out = dir();
    fs::create_dir_all(src()).map_err(|e| e.to_string())?;
    build_all(&out)?;
    inputs(&out)?;
    let hosts = references(&out)?;
    *HOSTS.lock().unwrap() = hosts;
    HEADLESS.store(true, Ordering::Relaxed);
    WANTED.store(true, Ordering::Relaxed);
    super::QEMU_MIB.store(1024, Ordering::Relaxed);
    let _ = super::DISK_SIZE_MIB.set(1024);
    super::SESSION_SECS.fetch_max(5400, Ordering::Relaxed);
    // `init` as released: test builds have it unoptimized, which makes checking a large
    // `.aot` file's signature take seconds.
    let r = build(Platform::Qemu, true, false).and_then(|loader| {
        disk_image(&qemu_disk(), None)?;
        boot(
            "workloads",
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

    #[test]
    fn text_is_fixed() {
        let t = text();
        assert_eq!(t.len(), TEXT_BYTES);
        assert_eq!(t, text());
        assert!(
            t.iter()
                .all(|&b| b == b' ' || b == b'\n' || b.is_ascii_lowercase())
        );
    }

    #[test]
    fn run_arguments() {
        let r = Run {
            args: "-d {out}/a.xz {in}/b",
            outputs: &[],
        };
        assert_eq!(args(&r, "/in", "/out", ""), ["-d", "/out/a.xz", "/in/b"]);
        let py = Run {
            args: "{py}/bench.py",
            outputs: &[],
        };
        assert_eq!(args(&py, "/in", "/out", ""), ["/bench.py"]);
    }
}
