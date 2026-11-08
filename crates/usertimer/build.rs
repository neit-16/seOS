//! Extracts the numeric value of the seL4 invocation label `ARMIRQSetTimeout` (added by
//! kernel/patches patch 5) from the installed libsel4 headers, so the Rust side stays in sync
//! with the kernel across config changes instead of hard-coding the number.

use std::path::PathBuf;
use std::process::Command;
use std::{env, fs};

fn main() {
    let prefix = PathBuf::from(env::var("SEL4_PREFIX").expect("SEL4_PREFIX"));
    let include = prefix.join("libsel4/include");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    // The array's size is the label's value; read it back from the object's symbol table.
    let probe = out.join("probe.c");
    let obj = out.join("probe.o");
    fs::write(
        &probe,
        "#include <sel4/sel4.h>\nchar probe[ARMIRQSetTimeout];\n",
    )
    .unwrap();
    let cc = cross_prefix();
    let status = Command::new(format!("{cc}gcc"))
        .arg("-I")
        .arg(&include)
        .args(["-c", "-o"])
        .arg(&obj)
        .arg(&probe)
        .status()
        .expect("compile label probe");
    assert!(status.success(), "label probe failed to compile");
    let syms = Command::new(format!("{cc}readelf"))
        .args(["-s"])
        .arg(&obj)
        .output()
        .expect("readelf");
    let text = String::from_utf8_lossy(&syms.stdout);
    // "  11: 0000...   51 OBJECT  GLOBAL DEFAULT  3 probe"
    let size = text
        .lines()
        .find(|l| l.ends_with(" probe"))
        .and_then(|l| l.split_whitespace().nth(2))
        .and_then(|s| s.parse::<u64>().ok())
        .expect("probe symbol size");
    fs::write(
        out.join("label.rs"),
        format!("/// seL4 invocation label ARMIRQSetTimeout, read from libsel4 at build time.\npub const SET_TIMEOUT: u64 = {size};\n"),
    )
    .unwrap();
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=SEL4_PREFIX");
}

/// The cross toolchain prefix, matching xtask (linux-gnu first, then bare-metal elf).
fn cross_prefix() -> &'static str {
    for p in ["aarch64-linux-gnu-", "aarch64-elf-"] {
        if Command::new(format!("{p}gcc"))
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            return p;
        }
    }
    panic!("no aarch64 cross compiler for the label probe");
}
