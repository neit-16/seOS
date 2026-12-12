//! `update` (ADR-63): remote updates of the A/B disk (ADR-62). `update verify
//! <bundle>` checks a bundle as `apply` will before writing a byte: a trusted
//! signer, the header's signature, then each part against its SHA-256, read a piece at a time.
//! The trusted key is built in (`SEOS_UPDATE_KEY`): this program is on the read-only system
//! slot, which only an update replaces.

use alloc::vec;

use libos::fs::File;
use libos::println;
use update::{Error, HEADER, Header, Part, RECORD, header, record_block};

use crate::{fail, usage};

/// The public key update bundles must be signed with (64 hexadecimal digits, from `xtask`).
fn trusted() -> [[u8; 32]; 1] {
    let hex = option_env!("SEOS_UPDATE_KEY").unwrap_or("");
    let mut key = [0u8; 32];
    for (k, pair) in key.iter_mut().zip(hex.as_bytes().chunks(2)) {
        *k = core::str::from_utf8(pair)
            .ok()
            .and_then(|p| u8::from_str_radix(p, 16).ok())
            .unwrap_or(0);
    }
    [key]
}

pub fn run(args: &[&str]) -> i64 {
    match args {
        ["verify", path] => match verify(path) {
            Ok(Ok(h)) => {
                println!(
                    "update: {path}: seOS {}, signed and whole (boot image {} bytes, system {} blocks of {})",
                    h.version(),
                    h.boot_len,
                    h.sys_len / RECORD as u64,
                    h.sys_blocks
                );
                0
            }
            Ok(Err(e)) => {
                let why = match e {
                    Error::Format => "not an update bundle",
                    Error::Untrusted => "signed with a key this system does not trust",
                    Error::Signature => "its signature does not match",
                    Error::Contents => "its contents are not what it signed",
                };
                println!("update: {path}: refused: {why}");
                1
            }
            Err(e) => fail("update", path, e),
        },
        _ => usage("update verify <bundle>"),
    }
}

/// The bundle's header, if every check passes; the I/O error, if one comes first.
fn verify(path: &str) -> Result<Result<Header, Error>, libos::Error> {
    let mut f = File::open(path)?;
    let mut buf = vec![0u8; 64 << 10];
    let page = &mut buf[..HEADER];
    if read_full(&mut f, page)? < HEADER {
        return Ok(Err(Error::Format));
    }
    let h = match header(page, &trusted()) {
        Ok(h) => h,
        Err(e) => return Ok(Err(e)),
    };
    let mut boot = Part::boot(&h);
    let mut left = h.boot_len;
    while left > 0 {
        let want = (left as usize).min(buf.len());
        let n = read_full(&mut f, &mut buf[..want])?;
        if n == 0 {
            return Ok(Err(Error::Contents));
        }
        boot.update(&buf[..n]);
        left -= n as u64;
    }
    if let Err(e) = boot.finish() {
        return Ok(Err(e));
    }
    f.seek(h.sys_at())?;
    let mut sys = Part::sys(&h);
    let mut record = vec![0u8; RECORD];
    for _ in 0..h.sys_len / RECORD as u64 {
        if read_full(&mut f, &mut record)? < RECORD {
            return Ok(Err(Error::Contents));
        }
        if let Err(e) = record_block(&record, &h) {
            return Ok(Err(e));
        }
        sys.update(&record);
    }
    Ok(sys.finish().map(|()| h))
}

/// Reads until `buf` is full or the file ends; how many bytes came.
fn read_full(f: &mut File, buf: &mut [u8]) -> Result<usize, libos::Error> {
    let mut at = 0;
    while at < buf.len() {
        let n = f.read(&mut buf[at..])?;
        if n == 0 {
            break;
        }
        at += n;
    }
    Ok(at)
}
