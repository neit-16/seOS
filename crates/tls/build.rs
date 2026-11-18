//! ring 0.17 builds no assembly for targets without an OS (`target_os = "none"`, ours), yet on
//! aarch64 its Rust code calls that assembly. The code is the same as Linux's (ELF), which ring
//! ships pregenerated: assemble those files here and link them (ADR-29). rust-sel4 does the same
//! with a fork of ring that calls "none" Linux-like; this keeps the released ring.
use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs};

/// Must match the ring in Cargo.lock.
const RING: &str = "ring-0.17.14";

fn ring_source() -> PathBuf {
    let home = env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env::var_os("HOME").expect("HOME")).join(".cargo"));
    let registry = home.join("registry/src");
    fs::read_dir(&registry)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|index| index.path().join(RING))
        .find(|p| p.join("pregenerated").is_dir())
        .unwrap_or_else(|| panic!("{RING} not found under {}", registry.display()))
}

fn run(cmd: &mut Command) {
    let status = cmd.status().unwrap_or_else(|e| panic!("{cmd:?}: {e}"));
    assert!(status.success(), "{cmd:?} failed");
}

fn main() {
    let target = |key| env::var(key).unwrap_or_default();
    if target("CARGO_CFG_TARGET_OS") != "none" || target("CARGO_CFG_TARGET_ARCH") != "aarch64" {
        return;
    }
    let ring = ring_source();
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let mut objects = Vec::new();
    for entry in fs::read_dir(ring.join("pregenerated")).unwrap().flatten() {
        let src = entry.path();
        let name = src.file_name().unwrap().to_string_lossy().into_owned();
        let Some(stem) = name.strip_suffix("-linux64.S") else {
            continue;
        };
        let obj = out.join(format!("{stem}.o"));
        run(Command::new("cc")
            .args(["--target=aarch64-unknown-none", "-c"])
            .arg("-I")
            .arg(ring.join("include"))
            .arg("-I")
            .arg(ring.join("pregenerated"))
            .arg(&src)
            .arg("-o")
            .arg(&obj));
        println!("cargo:rerun-if-changed={}", src.display());
        objects.push(obj);
    }
    assert!(
        !objects.is_empty(),
        "no aarch64 assembly in {}",
        ring.display()
    );
    let lib = out.join("libring_asm.a");
    let _ = fs::remove_file(&lib);
    // An archive in GNU format with a symbol index: the toolchain's llvm-ar (llvm-tools).
    let sysroot = Command::new(env::var("RUSTC").unwrap_or("rustc".into()))
        .args(["--print", "sysroot"])
        .output()
        .expect("rustc --print sysroot");
    let llvm_ar = PathBuf::from(String::from_utf8(sysroot.stdout).unwrap().trim())
        .join("lib/rustlib")
        .join(env::var("HOST").unwrap())
        .join("bin/llvm-ar");
    run(Command::new(llvm_ar)
        .args(["crs", "--format=gnu"])
        .arg(&lib)
        .args(&objects));
    println!(
        "cargo:rustc-link-search=native={}",
        Path::new(&out).display()
    );
    println!("cargo:rustc-link-lib=static=ring_asm");
}
