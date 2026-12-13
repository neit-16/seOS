//! What a module may hold before the interpreter takes it. wasmi cannot change one of its
//! limits alone, so they are all checked here, from the sections' headers, and wasmi runs
//! without its own.
//!
//! ADR-67: the limits are the
//! web's (the WebAssembly JS API's "implementation limitations", which every browser keeps),
//! not wasmi's strict ones, which refused brotli (5,076 data segments, 1,000
//! allowed), TinyGo's output (51 parameters, 32 allowed) and any module with two memories.
//! The number of functions still follows the memory the module was given. What
//! bounds the rest: a section's entries are never more than its bytes (below), a program's RAM
//! is its share (ADR-39), and wasmi compiles a function only when it first runs.
//!
//! a list section whose entry count is more than
//! its bytes is refused too. wasmparser reserves room for the count it reads before reading the
//! entries: an 86-byte import section that claimed 638,280 imports asked for 44 MB, and the
//! allocation failure ended the process.

use alloc::format;
use alloc::string::String;

/// Functions per MiB of the module's memory, and the floor and ceiling (10,000 was wasmi's
/// fixed limit before; 1,000,000 the web's): 64,000 with the default 16 MiB, 1,000,000 from
/// 250 MiB. The interpreter compiles a function when it first runs: one that never runs costs
/// a few dozen bytes.
const FUNCTIONS_PER_MIB: u32 = 4_000;
const FUNCTIONS_MIN: u32 = 10_000;
pub const FUNCTIONS_MAX: u32 = 1_000_000;
/// The web's limits.
const MAX_GLOBALS: u64 = 1_000_000;
const MAX_TABLES: u64 = 100_000;
const MAX_MEMORIES: u64 = 100;
const MAX_ELEMENT_SEGMENTS: u64 = 10_000_000;
const MAX_DATA_SEGMENTS: u64 = 100_000;
const MAX_PARAMS: u64 = 1_000;
const MAX_RESULTS: u64 = 1_000;
/// Against floods of tiny functions (compile-time work): at least 40 bytes a function on
/// average, once the code is 1,000 bytes or more.
const MIN_AVG_FUNCTION_BYTES: u64 = 40;
const AVG_FROM_BYTES: u64 = 1_000;

/// The functions a module with `mib` MiB of memory may have.
pub fn max_functions(mib: u32) -> u32 {
    mib.saturating_mul(FUNCTIONS_PER_MIB)
        .clamp(FUNCTIONS_MIN, FUNCTIONS_MAX)
}

/// Reads an unsigned LEB128 of at most 35 bits.
fn leb(b: &[u8], at: &mut usize) -> Option<u64> {
    let (mut v, mut shift) = (0u64, 0);
    loop {
        let byte = *b.get(*at)?;
        *at += 1;
        v |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(v);
        }
        shift += 7;
        if shift > 35 {
            return None;
        }
    }
}

/// Skips a value type: one byte, or a reference type with its heap type (`ref null ht`,
/// `ref ht`).
fn skip_valtype(b: &[u8], at: &mut usize) -> Option<()> {
    match *b.get(*at)? {
        0x63 | 0x64 => {
            *at += 1;
            // The heap type: a signed LEB128 (a type index, or an abstract type).
            while *b.get(*at)? & 0x80 != 0 {
                *at += 1;
            }
            *at += 1;
        }
        _ => *at += 1,
    }
    Some(())
}

fn skip_limits(b: &[u8], at: &mut usize) -> Option<()> {
    let flags = *b.get(*at)?;
    *at += 1;
    leb(b, at)?;
    if flags & 1 != 0 {
        leb(b, at)?;
    }
    if flags & 8 != 0 {
        leb(b, at)?; // custom page size
    }
    Some(())
}

fn skip_name(b: &[u8], at: &mut usize) -> Option<()> {
    let len = leb(b, at)? as usize;
    *at = at.checked_add(len).filter(|&e| e <= b.len())?;
    Some(())
}

/// What the import section brings: functions, tables, memories, globals.
fn imports(b: &[u8], mut at: usize) -> Option<[u64; 4]> {
    let mut n = [0u64; 4];
    for _ in 0..leb(b, &mut at)? {
        skip_name(b, &mut at)?;
        skip_name(b, &mut at)?;
        let kind = *b.get(at)?;
        at += 1;
        match kind {
            0x00 => {
                leb(b, &mut at)?;
            }
            0x01 => {
                skip_valtype(b, &mut at)?;
                skip_limits(b, &mut at)?;
            }
            0x02 => skip_limits(b, &mut at)?,
            0x03 => {
                skip_valtype(b, &mut at)?;
                at += 1; // mutability
            }
            0x04 => {
                at += 1; // tag attribute
                leb(b, &mut at)?;
                continue;
            }
            _ => return None,
        }
        n[kind as usize] += 1;
    }
    Some(n)
}

/// The most parameters and results any function type has (`None`: a type this check does not
/// know, which wasmi then judges).
fn type_arity(b: &[u8], mut at: usize) -> Option<(u64, u64)> {
    let (mut params, mut results) = (0, 0);
    for _ in 0..leb(b, &mut at)? {
        if *b.get(at)? != 0x60 {
            return None;
        }
        at += 1;
        let p = leb(b, &mut at)?;
        for _ in 0..p {
            skip_valtype(b, &mut at)?;
        }
        let r = leb(b, &mut at)?;
        for _ in 0..r {
            skip_valtype(b, &mut at)?;
        }
        (params, results) = (params.max(p), results.max(r));
    }
    Some((params, results))
}

/// Checks a module's sections against the limits; `Err` says which one it is over.
pub fn check(bytes: &[u8], max_functions: u32) -> Result<(), String> {
    let bad = |what: String| Err(format!("bad module: {what}"));
    let over = |what: &str, n: u64, max: u64| {
        Err(format!(
            "too large a module: {n} {what} (at most {max} here)"
        ))
    };
    let mut at = 8;
    let (mut imported, mut functions, mut code_bytes) = ([0u64; 4], 0u64, 0u64);
    while at < bytes.len() {
        let id = bytes[at];
        at += 1;
        let Some(size) = leb(bytes, &mut at) else {
            break;
        };
        let body = at;
        let end = body.saturating_add(size as usize).min(bytes.len());
        let section = &bytes[..end];
        // List sections: type, import, function, table, memory, global, export, element,
        // code, data, tag. Others (custom, start, data count, unknown) are wasmi's to judge.
        let mut c = body;
        let count = if matches!(id, 1..=7 | 9..=11 | 13) {
            match leb(bytes, &mut c) {
                Some(n) if n > size => {
                    return bad(format!("section {id} claims {n} entries in {size} bytes"));
                }
                Some(n) => n,
                None => 0,
            }
        } else {
            0
        };
        match id {
            1 => {
                if let Some((p, r)) = type_arity(section, body) {
                    if p > MAX_PARAMS {
                        return over("parameters in a function type", p, MAX_PARAMS);
                    }
                    if r > MAX_RESULTS {
                        return over("results in a function type", r, MAX_RESULTS);
                    }
                }
            }
            2 => match imports(section, body) {
                Some(n) => imported = n,
                None => return bad(String::from("an import it cannot read")),
            },
            3 => functions = count,
            4 if count + imported[1] > MAX_TABLES => {
                return over("tables", count + imported[1], MAX_TABLES);
            }
            5 if count + imported[2] > MAX_MEMORIES => {
                return over("memories", count + imported[2], MAX_MEMORIES);
            }
            6 if count + imported[3] > MAX_GLOBALS => {
                return over("globals", count + imported[3], MAX_GLOBALS);
            }
            9 if count > MAX_ELEMENT_SEGMENTS => {
                return over("element segments", count, MAX_ELEMENT_SEGMENTS);
            }
            10 => code_bytes = size,
            11 if count > MAX_DATA_SEGMENTS => {
                return over("data segments", count, MAX_DATA_SEGMENTS);
            }
            _ => {}
        }
        at = body.saturating_add(size as usize);
    }
    let all = functions + imported[0];
    if all > max_functions as u64 {
        let hint = if max_functions < FUNCTIONS_MAX {
            "; more memory allows more: memory_mib, --memory"
        } else {
            ""
        };
        return Err(format!(
            "too large a module: {all} functions (at most {max_functions} here{hint})"
        ));
    }
    if code_bytes >= AVG_FROM_BYTES
        && functions > 0
        && code_bytes / functions < MIN_AVG_FUNCTION_BYTES
    {
        return bad(format!(
            "{functions} functions in {code_bytes} bytes of code (at least {MIN_AVG_FUNCTION_BYTES} bytes each on average)"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    fn leb_bytes(mut v: u64) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                out.push(b);
                return out;
            }
            out.push(b | 0x80);
        }
    }

    fn section(id: u8, body: &[u8]) -> Vec<u8> {
        let mut s = alloc::vec![id];
        s.extend(leb_bytes(body.len() as u64));
        s.extend_from_slice(body);
        s
    }

    /// A module of `n` functions of type `() -> ()`, each `n_body` bytes of `nop`s and `end`,
    /// importing `fd_write` (a function) and a memory if asked.
    fn module(n: u64, body_len: usize, import_memory: bool) -> Vec<u8> {
        let mut m = b"\0asm\x01\0\0\0".to_vec();
        m.extend(section(1, &[1, 0x60, 0, 0]));
        let mut imports = alloc::vec![if import_memory { 2 } else { 1 }];
        for (module, name, desc) in [
            ("wasi", "fd_write", &[0x00u8, 0][..]),
            ("env", "memory", &[0x02, 0x00, 1][..]),
        ]
        .iter()
        .take(if import_memory { 2 } else { 1 })
        {
            imports.extend(leb_bytes(module.len() as u64));
            imports.extend(module.as_bytes());
            imports.extend(leb_bytes(name.len() as u64));
            imports.extend(name.as_bytes());
            imports.extend(*desc);
        }
        m.extend(section(2, &imports));
        let mut funcs = leb_bytes(n);
        funcs.extend(core::iter::repeat_n(0u8, n as usize));
        m.extend(section(3, &funcs));
        m.extend(section(5, &[1, 0x00, 1]));
        let mut code = leb_bytes(n);
        for _ in 0..n {
            let mut f = alloc::vec![0u8]; // no locals
            f.extend(core::iter::repeat_n(0x01u8, body_len.saturating_sub(2)));
            f.push(0x0b);
            code.extend(leb_bytes(f.len() as u64));
            code.extend(f);
        }
        m.extend(section(10, &code));
        m
    }

    #[test]
    fn functions_follow_memory() {
        assert_eq!(max_functions(1), FUNCTIONS_MIN);
        assert_eq!(max_functions(16), 64_000);
        assert_eq!(max_functions(250), FUNCTIONS_MAX);
        assert_eq!(max_functions(1024), FUNCTIONS_MAX);
        // 20,000 functions (and one import): too many for 4 MiB, fine for 6 MiB.
        let m = module(20_000, 48, false);
        let e = check(&m, max_functions(4)).unwrap_err();
        assert!(e.contains("20001 functions"), "{e}");
        assert!(e.contains("memory_mib"), "{e}");
        assert_eq!(check(&m, max_functions(6)), Ok(()));
        let e = check(&module(1_000_001, 8, false), FUNCTIONS_MAX).unwrap_err();
        assert!(!e.contains("memory_mib"), "{e}");
    }

    #[test]
    fn the_webs_limits() {
        // Tiny functions: 2,000 of 4 bytes is a flood.
        let e = check(&module(2_000, 4, false), FUNCTIONS_MAX).unwrap_err();
        assert!(e.contains("at least 40 bytes"), "{e}");
        // A memory imported and one defined: two, fine (multi-memory).
        assert_eq!(check(&module(1, 48, true), FUNCTIONS_MAX), Ok(()));
        // 51 parameters (TinyGo's), fine; 1,001, not.
        let params = |n: usize| {
            let mut m = b"\0asm\x01\0\0\0".to_vec();
            let mut t = alloc::vec![1, 0x60];
            t.extend(leb_bytes(n as u64));
            t.extend(core::iter::repeat_n(0x7fu8, n));
            t.push(0);
            m.extend(section(1, &t));
            check(&m, FUNCTIONS_MAX)
        };
        assert_eq!(params(51), Ok(()));
        let e = params(1_001).unwrap_err();
        assert!(e.contains("1001 parameters"), "{e}");
        // 5,076 data segments (brotli's), fine; 100,001, not.
        let data = |n: u64| {
            let mut m = b"\0asm\x01\0\0\0".to_vec();
            let mut d = leb_bytes(n);
            for _ in 0..n {
                d.extend([1, 0]); // passive, no bytes
            }
            m.extend(section(11, &d));
            check(&m, FUNCTIONS_MAX)
        };
        assert_eq!(data(5_076), Ok(()));
        let e = data(100_001).unwrap_err();
        assert!(e.contains("100001 data segments"), "{e}");
        // The fuzzer's find: 638,280 imports claimed in a few bytes.
        let mut m = b"\0asm\x01\0\0\0".to_vec();
        let mut imports = leb_bytes(638_280);
        imports.extend([0u8; 82]);
        m.extend(section(2, &imports));
        let e = check(&m, FUNCTIONS_MAX).unwrap_err();
        assert!(e.contains("section 2 claims 638280 entries"), "{e}");
    }

    #[test]
    fn broken_modules_never_panic() {
        let good = module(50, 48, false);
        let mut x = 0x2545_f491_4f6c_dd1du64;
        for _ in 0..20_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let mut m = good.clone();
            let at = (x as usize) % m.len();
            m[at] = (x >> 32) as u8;
            m.truncate(8 + ((x >> 40) as usize % m.len()));
            let _ = check(&m, FUNCTIONS_MAX);
        }
    }
}
