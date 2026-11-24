//! The `.aot` file (ADR-42): a WebAssembly module compiled ahead of time on the host by
//! `cargo xtask aot`, signed with Ed25519. `init` checks it (`check`) before it maps a byte of
//! it executable; `xtask` makes it (`sign`). No I/O, no allocation: host tested.
//!
//! Layout: one header page, then the compiled module (Wasmtime's `.cwasm`), page-aligned.
//! - 0..8     magic `seOSaot1`
//! - 8..40    the signer's Ed25519 public key
//! - 40..104  the signature
//! - 104..136 SHA-256 of the `.wasm` it was compiled from
//! - 136..144 the compiled module's length (little-endian)
//! - 144..4096 zero
//!
//! Signed: `seOSaot1 || wasm SHA-256 || length || SHA-256 of the compiled module`.
#![no_std]

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};

pub const MAGIC: [u8; 8] = *b"seOSaot1";
/// The header page; the compiled module starts right after it.
pub const HEADER: usize = 4096;
const KEY: core::ops::Range<usize> = 8..40;
const SIG: core::ops::Range<usize> = 40..104;
const WASM: core::ops::Range<usize> = 104..136;
const LEN: core::ops::Range<usize> = 136..144;
const USED: usize = 144;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// Not an `.aot` file (magic), or a header field that is not zero where it must be.
    Format,
    /// The length disagrees with the bytes there are.
    Length,
    /// Bytes after the module, up to the end of what is checked, are not zero.
    Trailing,
    /// Signed with a key not in the trusted list.
    Untrusted,
    /// The signature does not match.
    Signature,
}

/// What a checked file says about itself.
#[derive(Debug, PartialEq, Eq)]
pub struct Checked<'a> {
    pub key: [u8; 32],
    pub wasm_sha256: [u8; 32],
    /// The compiled module.
    pub module: &'a [u8],
}

fn message(wasm_sha256: &[u8], len: u64, module_sha256: &[u8]) -> [u8; 80] {
    let mut m = [0u8; 80];
    m[..8].copy_from_slice(&MAGIC);
    m[8..40].copy_from_slice(wasm_sha256);
    m[40..48].copy_from_slice(&len.to_le_bytes());
    m[48..].copy_from_slice(module_sha256);
    m
}

/// The header page, checked but for the signature (which needs the module's bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub key: [u8; 32],
    sig: [u8; 64],
    pub wasm_sha256: [u8; 32],
    /// The compiled module's length.
    pub len: u64,
}

/// Checks the header page (the first `HEADER` bytes of `page`): magic, zero padding, a
/// trusted key.
pub fn header(page: &[u8], trusted: &[[u8; 32]]) -> Result<Header, Error> {
    if page.len() < HEADER || page[..8] != MAGIC || page[USED..HEADER].iter().any(|&b| b != 0) {
        return Err(Error::Format);
    }
    let key: [u8; 32] = page[KEY].try_into().unwrap();
    if !trusted.contains(&key) {
        return Err(Error::Untrusted);
    }
    Ok(Header {
        key,
        sig: page[SIG].try_into().unwrap(),
        wasm_sha256: page[WASM].try_into().unwrap(),
        len: u64::from_le_bytes(page[LEN].try_into().unwrap()),
    })
}

/// The signature check, fed the bytes after the header page in pieces (`init` sees a sealed
/// region one frame at a time): the module's bytes are hashed, any byte after them must be zero.
pub struct Verifier {
    header: Header,
    sha: Sha256,
    seen: u64,
}

impl Verifier {
    pub fn new(header: Header) -> Self {
        Verifier {
            header,
            sha: Sha256::new(),
            seen: 0,
        }
    }

    pub fn update(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let left = (self.header.len - self.seen).min(bytes.len() as u64) as usize;
        self.sha.update(&bytes[..left]);
        self.seen += left as u64;
        if bytes[left..].iter().any(|&b| b != 0) {
            return Err(Error::Trailing);
        }
        Ok(())
    }

    /// The header, if all of the module came and the signature matches.
    pub fn finish(self) -> Result<Header, Error> {
        if self.seen != self.header.len {
            return Err(Error::Length);
        }
        let h = self.header;
        let digest: [u8; 32] = self.sha.finalize().into();
        VerifyingKey::from_bytes(&h.key)
            .and_then(|k| {
                k.verify_strict(
                    &message(&h.wasm_sha256, h.len, &digest),
                    &Signature::from_bytes(&h.sig),
                )
            })
            .map_err(|_| Error::Signature)?;
        Ok(h)
    }
}

/// Checks `data`: a whole `.aot` file, possibly followed by bytes that must all be zero (the
/// rest of the last page). Every byte of `data` is either signed or zero, so nothing unsigned
/// can become executable with it.
pub fn check<'a>(data: &'a [u8], trusted: &[[u8; 32]]) -> Result<Checked<'a>, Error> {
    let h = header(data, trusted)?;
    let end = usize::try_from(h.len)
        .ok()
        .and_then(|l| l.checked_add(HEADER))
        .filter(|&e| e <= data.len())
        .ok_or(Error::Length)?;
    let mut v = Verifier::new(h);
    v.update(&data[HEADER..])?;
    let h = v.finish()?;
    Ok(Checked {
        key: h.key,
        wasm_sha256: h.wasm_sha256,
        module: &data[HEADER..end],
    })
}

/// The header page for `module`, compiled from a `.wasm` whose SHA-256 is `wasm_sha256`,
/// signed with the 32-byte Ed25519 secret `secret`. The file is this page, then `module`.
pub fn sign(module: &[u8], wasm_sha256: &[u8; 32], secret: &[u8; 32]) -> [u8; HEADER] {
    let key = SigningKey::from_bytes(secret);
    let len = module.len() as u64;
    let mut h = [0u8; HEADER];
    h[..8].copy_from_slice(&MAGIC);
    h[KEY].copy_from_slice(key.verifying_key().as_bytes());
    let digest: [u8; 32] = Sha256::digest(module).into();
    h[SIG].copy_from_slice(&key.sign(&message(wasm_sha256, len, &digest)).to_bytes());
    h[WASM].copy_from_slice(wasm_sha256);
    h[LEN].copy_from_slice(&len.to_le_bytes());
    h
}

/// The public key of a 32-byte secret, for `/etc/aot-keys`.
pub fn public_key(secret: &[u8; 32]) -> [u8; 32] {
    SigningKey::from_bytes(secret).verifying_key().to_bytes()
}

/// The keys of `/etc/aot-keys`: one per line, 64 hexadecimal digits, then anything (a name);
/// `#` starts a comment. Lines that are not a key are skipped; at most `out.len()` keys are
/// kept. Returns how many.
pub fn parse_keys(text: &str, out: &mut [[u8; 32]]) -> usize {
    let mut n = 0;
    for line in text
        .lines()
        .map(|l| l.split('#').next().unwrap_or("").trim())
    {
        if n == out.len() {
            break;
        }
        let Some(hex) = line.split_whitespace().next().filter(|h| h.len() == 64) else {
            continue;
        };
        let mut key = [0u8; 32];
        let ok = key.iter_mut().enumerate().all(|(i, b)| {
            u8::from_str_radix(&hex[2 * i..2 * i + 2], 16)
                .map(|v| *b = v)
                .is_ok()
        });
        if ok {
            out[n] = key;
            n += 1;
        }
    }
    n
}

/// SHA-256 of a `.wasm`, as the header holds it.
pub fn wasm_sha256(wasm: &[u8]) -> [u8; 32] {
    Sha256::digest(wasm).into()
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    const SECRET: [u8; 32] = [7; 32];

    fn file(module: &[u8], pad: usize) -> Vec<u8> {
        let mut f = sign(module, &wasm_sha256(b"\0asm"), &SECRET).to_vec();
        f.extend_from_slice(module);
        f.resize(f.len() + pad, 0);
        f
    }

    #[test]
    fn signed_file_checks() {
        let module = b"compiled bytes".repeat(500);
        let f = file(&module, 4096 - module.len() % 4096);
        let c = check(&f, &[[1; 32], public_key(&SECRET)]).unwrap();
        assert_eq!(c.module, &module[..]);
        assert_eq!(c.wasm_sha256, wasm_sha256(b"\0asm"));
        assert_eq!(c.key, public_key(&SECRET));
    }

    #[test]
    fn every_change_is_refused() {
        let module = b"code".repeat(100);
        let good = file(&module, 100);
        let trusted = [public_key(&SECRET)];
        assert_eq!(check(&good, &[[1; 32]]), Err(Error::Untrusted));
        // A changed byte of code, of the wasm hash, of the signature.
        for at in [HEADER + 3, 110, 50] {
            let mut f = good.clone();
            f[at] ^= 1;
            assert_eq!(check(&f, &trusted), Err(Error::Signature), "byte {at}");
        }
        // Unsigned bytes after the module, or in the header's padding.
        let mut f = good.clone();
        *f.last_mut().unwrap() = 0xd6;
        assert_eq!(check(&f, &trusted), Err(Error::Trailing));
        let mut f = good.clone();
        f[200] = 1;
        assert_eq!(check(&f, &trusted), Err(Error::Format));
        // Cut short, a length past the end, a wrong magic.
        assert_eq!(check(&good[..HEADER + 10], &trusted), Err(Error::Length));
        let mut f = good.clone();
        f[LEN].copy_from_slice(&u64::MAX.to_le_bytes());
        assert_eq!(check(&f, &trusted), Err(Error::Length));
        let mut f = good.clone();
        f[0] = b'S';
        assert_eq!(check(&f, &trusted), Err(Error::Format));
        assert_eq!(check(&good[..100], &trusted), Err(Error::Format));
        // A shorter length (signed bytes then count as trailing, and are not zero).
        let mut f = good.clone();
        f[LEN].copy_from_slice(&10u64.to_le_bytes());
        assert_eq!(check(&f, &trusted), Err(Error::Trailing));
    }

    #[test]
    fn checks_in_pieces() {
        let module = b"frame by frame".repeat(1000);
        let f = file(&module, 3000);
        let trusted = [public_key(&SECRET)];
        let mut v = Verifier::new(header(&f, &trusted).unwrap());
        for piece in f[HEADER..].chunks(4096) {
            v.update(piece).unwrap();
        }
        assert_eq!(v.finish().unwrap().len, module.len() as u64);
        // Stopped before the module's end.
        let mut v = Verifier::new(header(&f, &trusted).unwrap());
        v.update(&f[HEADER..HEADER + 100]).unwrap();
        assert_eq!(v.finish(), Err(Error::Length));
    }

    #[test]
    fn reads_key_lists() {
        let k = public_key(&SECRET);
        let hex: std::string::String = k.iter().map(|b| std::format!("{b:02x}")).collect();
        let text = std::format!(
            "# trusted\n{hex} build host\n\nnot-a-key\n{} # short\nzz{}\n",
            &hex[2..],
            &hex[2..]
        );
        let mut out = [[0; 32]; 4];
        assert_eq!(parse_keys(&text, &mut out), 1);
        assert_eq!(out[0], k);
        let many = std::format!("{hex}\n{hex}\n{hex}\n");
        assert_eq!(parse_keys(&many, &mut out[..2]), 2);
    }
}
