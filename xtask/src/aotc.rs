//! ADR-42: WebAssembly modules compiled ahead of time for `/bin/aot`, and signed.
//! - `cargo xtask aot <in.wasm> [-o out.aot] [--key secret]`: one module; the key defaults to
//!   the development key.
//! - Test disks: every module `/bin/aot` is tested with gets its `.aot` beside its `.wasm`, and
//!   `/etc/aot-keys` lists the development key.
//!
//! The development key (`target/aot-dev.key`, 32 random bytes) is made on first use and never
//! leaves `target/`. Compiled modules are cached by the SHA-256 of their `.wasm`
//! (`target/aot-cache`): Cranelift takes seconds on the larger applications.

use std::fs;
use std::path::{Path, PathBuf};

use super::{Result, root};

/// Wasmtime's settings for seOS. `/bin/aot`'s engine must use the same, or Wasmtime refuses the
/// module (apps/wasm/src/aot.rs, `config`).
fn config() -> Result<wasmtime::Config> {
    let mut c = wasmtime::Config::new();
    // What target-lexicon makes of seOS's target name; the engine there compares it.
    c.target("aarch64-sel4").map_err(|e| format!("{e:?}"))?;
    // No signal handlers, no virtual memory on seOS: bounds checked by instructions, memories in
    // the heap, no copy-on-write images.
    c.signals_based_traps(false)
        .memory_reservation(0)
        .memory_guard_size(0)
        .memory_reservation_for_growth(0)
        .memory_init_cow(false)
        // The CPU limit (fuel), as `/bin/wasm` always has one.
        .consume_fuel(true)
        .wasm_gc(true)
        .wasm_function_references(true)
        .wasm_exceptions(true)
        .wasm_custom_page_sizes(true);

    Ok(c)
}

/// an engine with `/bin/aot`'s settings (what it accepts, `spec`).
pub fn engine() -> Result<wasmtime::Engine> {
    wasmtime::Engine::new(&config()?).map_err(|e| format!("{e:?}"))
}

/// `wasm` compiled for `/bin/aot` (Wasmtime's `.cwasm`), from the cache when it is there.
pub fn compile(wasm: &[u8]) -> Result<Vec<u8>> {
    let hash: String = aotfile::wasm_sha256(wasm)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let cache = root().join("target/aot-cache");
    // `-2`: compiled with the component model on (Wasmtime refuses older files).
    // `-3`: GC, function references and exceptions on.
    let cached = cache.join(format!("{hash}-3.cwasm"));
    if let Ok(m) = fs::read(&cached) {
        return Ok(m);
    }
    let engine = wasmtime::Engine::new(&config()?).map_err(|e| format!("{e:?}"))?;
    // ADR-43: a WASI Preview 2 component (its layer field says so), or a module.
    let module = if wasm.len() >= 8 && wasm[6..8] == [1, 0] {
        engine.precompile_component(wasm)
    } else {
        engine.precompile_module(wasm)
    }
    .map_err(|e| format!("{e:?}"))?;
    fs::create_dir_all(&cache).map_err(|e| e.to_string())?;
    fs::write(&cached, &module).map_err(|e| e.to_string())?;
    Ok(module)
}

/// The development key's secret, made on first use.
pub fn dev_key() -> Result<[u8; 32]> {
    key_file("target/aot-dev.key")
}

/// ADR-63: the development key of update bundles, made on first use.
pub fn update_key() -> Result<[u8; 32]> {
    key_file("target/update-dev.key")
}

/// The update bundles' trusted public key (hexadecimal), built into `update`: from
/// `SEOS_UPDATE_KEY` when set (a release key, whose secret the maintainer keeps), else the development
/// key's.
pub fn update_public_hex() -> Result<String> {
    if let Ok(k) = std::env::var("SEOS_UPDATE_KEY") {
        if k.len() != 64 || !k.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!(
                "SEOS_UPDATE_KEY: {k:?} is not an Ed25519 public key (64 hexadecimal digits)"
            ));
        }
        return Ok(k.to_ascii_lowercase());
    }
    // a release never trusts the build machine's own key,
    // which anyone with a copy of `target/` could sign with.
    if super::reproducible() {
        return Err(String::from(
            "a release needs its update key: SEOS_UPDATE_KEY=<the release key's public key, hex> (ADR-63); the development key is for test builds",
        ));
    }
    Ok(aotfile::public_key(&update_key()?)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

fn key_file(rel: &str) -> Result<[u8; 32]> {
    let path = root().join(rel);
    if let Ok(k) = fs::read(&path) {
        return k
            .try_into()
            .map_err(|_| format!("{}: not 32 bytes", path.display()));
    }
    let mut k = [0u8; 32];
    use std::io::Read;
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut k))
        .map_err(|e| format!("/dev/urandom: {e}"))?;
    fs::create_dir_all(root().join("target")).map_err(|e| e.to_string())?;
    fs::write(&path, k).map_err(|e| e.to_string())?;
    Ok(k)
}

/// A line of `/etc/aot-keys` for `secret`'s public key.
pub fn key_line(secret: &[u8; 32], name: &str) -> String {
    let hex: String = aotfile::public_key(secret)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("{hex} {name}\n")
}

/// The `.aot` file for `wasm`, signed with `secret`.
pub fn make(wasm: &[u8], secret: &[u8; 32]) -> Result<Vec<u8>> {
    let module = compile(wasm)?;
    let mut out = aotfile::sign(&module, &aotfile::wasm_sha256(wasm), secret).to_vec();
    out.extend_from_slice(&module);
    Ok(out)
}

/// `cargo xtask aot <in.wasm> [-o out.aot] [--key secret]`.
pub fn command(args: &[String]) -> Result {
    let value = |flag: &str| {
        args.iter()
            .skip_while(|a| *a != flag)
            .nth(1)
            .map(PathBuf::from)
    };
    let input = args
        .iter()
        .skip(1)
        .find(|a| a.ends_with(".wasm"))
        .map(PathBuf::from)
        .ok_or("usage: cargo xtask aot <in.wasm> [-o out.aot] [--key secret]")?;
    let out = value("-o").unwrap_or_else(|| input.with_extension("aot"));
    let secret = match value("--key") {
        Some(k) => fs::read(&k)
            .map_err(|e| format!("{}: {e}", k.display()))?
            .try_into()
            .map_err(|_| "a key is 32 bytes".to_string())?,
        None => dev_key()?,
    };
    let wasm = fs::read(&input).map_err(|e| format!("{}: {e}", input.display()))?;
    let file = make(&wasm, &secret)?;
    fs::write(&out, &file).map_err(|e| format!("{}: {e}", out.display()))?;
    println!(
        "{}: {} bytes, signed by {}",
        out.display(),
        file.len(),
        key_line(&secret, "").trim()
    );
    Ok(())
}

/// Beside each `<name>.wasm` in `dir` (a disk tree's directory), its signed `<name>.aot`.
pub fn sign_dir(dir: &Path, secret: &[u8; 32]) -> Result {
    for entry in fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let path = entry.map_err(|e| e.to_string())?.path();
        // `many.wasm` tests wasmi's limit on functions (60,001 of them: 15 MB compiled).
        if path.extension().is_some_and(|e| e == "wasm")
            && path.file_name().is_some_and(|n| n != "many.wasm")
        {
            let wasm = fs::read(&path).map_err(|e| e.to_string())?;
            // A module xtask keeps broken on purpose (the fuzzer's) does not compile.
            if let Ok(file) = make(&wasm, secret) {
                fs::write(path.with_extension("aot"), file).map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(())
}

/// `sign_dir` in `dir` and every directory below it.
pub fn sign_tree(dir: &Path, secret: &[u8; 32]) -> Result {
    sign_dir(dir, secret)?;
    for entry in fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.is_dir() && !path.is_symlink() {
            sign_tree(&path, secret)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiles_and_signs() {
        // The smallest module with a `_start`.
        let wasm = b"\0asm\x01\0\0\0\x01\x04\x01\x60\0\0\x03\x02\x01\0\x07\x0a\x01\x06_start\0\0\x0a\x04\x01\x02\0\x0b";
        let secret = [9u8; 32];
        let file = make(wasm, &secret).unwrap();
        let c = aotfile::check(&file, &[aotfile::public_key(&secret)]).unwrap();
        assert_eq!(c.wasm_sha256, aotfile::wasm_sha256(wasm));
        assert!(c.module.starts_with(b"\x7fELF"));
        assert!(make(b"\0asm\x01\0\0\0\x01", &secret).is_err());
    }
}
