//! An update bundle (ADR-63): a new boot image and system slot for the A/B disk
//! (ADR-62), signed with Ed25519 on the build machine (`cargo xtask update-bundle`), checked on
//! seOS before a byte of it is written (`update`). No I/O, no allocation: host tested.
//!
//! Layout: one header page, the boot image (padded to a page), then the system slot's image as
//! records of its non-zero 4 KiB blocks: the block's number (u32, little-endian), its bytes.
//! - 0..8     magic `seOSupd2` (`seOSupd1`)
//! - 8..40    the signer's Ed25519 public key
//! - 40..104  the signature
//! - 104..136 the version (UTF-8, zero padded)
//! - 136..144 the boot image's length
//! - 144..176 its SHA-256
//! - 176..184 the system records' length
//! - 184..216 their SHA-256
//! - 216..224 the system slot's size in blocks
//! - 224..240 the kind of machine it is for (`vbox`, `qemu-efi`, `qemu`; UTF-8, zero padded;
//!   magic `seOSupd2`: the boot image carries that machine's device tree)
//! - 240..4096 zero
//!
//! Signed: the magic and bytes 104..240. The header is checked alone first: a bundle from an
//! untrusted signer, or altered, is refused before anything else is read.
#![no_std]

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};

pub const MAGIC: [u8; 8] = *b"seOSupd2";
pub const HEADER: usize = 4096;
pub const BLOCK: usize = 4096;
/// whether a bundle of version `new` may replace the running
/// version without being asked to: `Some(true)` when it is the same or newer, `Some(false)` when
/// older, `None` when either is not a version (`major.minor.patch`, a `-pre-release` ranked
/// below its release, `+build` ignored). Refusing older bundles stops a downgrade to a signed
/// release with known holes (a server or a network in the middle serving an old bundle).
pub fn not_older(new: &str, running: &str) -> Option<bool> {
    let ((a, a_pre), (b, b_pre)) = (semver(new)?, semver(running)?);
    Some(match a.cmp(&b) {
        core::cmp::Ordering::Greater => true,
        core::cmp::Ordering::Less => false,
        core::cmp::Ordering::Equal => match (a_pre, b_pre) {
            (None, _) => true,
            (Some(_), None) => false,
            // shortcut: pre-releases compare as text ("rc.10" before "rc.9"), until releases
            // number theirs past 9.
            (Some(x), Some(y)) => x >= y,
        },
    })
}

/// `major.minor.patch` and the pre-release, if `v` is such a version.
fn semver(v: &str) -> Option<([u64; 3], Option<&str>)> {
    let v = v.split('+').next()?;
    let (core, pre) = match v.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (v, None),
    };
    let mut n = [0u64; 3];
    let mut parts = core.split('.');
    for x in n.iter_mut() {
        *x = parts.next()?.parse().ok()?;
    }
    if parts.next().is_some() {
        return None;
    }
    Some((n, pre))
}

/// A system record: the block's number, then the block.
pub const RECORD: usize = 4 + BLOCK;
const KEY: core::ops::Range<usize> = 8..40;
const SIG: core::ops::Range<usize> = 40..104;
const SIGNED: core::ops::Range<usize> = 104..240;
const VERSION: core::ops::Range<usize> = 104..136;
const BOOT_LEN: core::ops::Range<usize> = 136..144;
const BOOT_SHA: core::ops::Range<usize> = 144..176;
const SYS_LEN: core::ops::Range<usize> = 176..184;
const SYS_SHA: core::ops::Range<usize> = 184..216;
const SYS_BLOCKS: core::ops::Range<usize> = 216..224;
const PLATFORM: core::ops::Range<usize> = 224..240;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// Not a bundle (magic), or not zero where it must be, or a length that makes no sense.
    Format,
    /// Signed with a key not in the trusted list.
    Untrusted,
    /// The signature does not match the header.
    Signature,
    /// A part is not what the header says (its SHA-256, or a block beyond the slot).
    Contents,
}

/// A checked header: what the bundle holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub key: [u8; 32],
    pub version: [u8; 32],
    pub boot_len: u64,
    pub boot_sha256: [u8; 32],
    pub sys_len: u64,
    pub sys_sha256: [u8; 32],
    pub sys_blocks: u64,
    pub platform: [u8; 16],
}

impl Header {
    /// The version as text.
    pub fn version(&self) -> &str {
        text(&self.version)
    }

    /// The kind of machine it is for (`/usr/lib/os-release`'s `VARIANT_ID` there).
    pub fn platform(&self) -> &str {
        text(&self.platform)
    }

    /// Where the system records start: after the header and the padded boot image.
    pub fn sys_at(&self) -> u64 {
        HEADER as u64 + self.boot_len.next_multiple_of(BLOCK as u64)
    }
}

/// A zero-padded UTF-8 field as text.
fn text(field: &[u8]) -> &str {
    let n = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    core::str::from_utf8(&field[..n]).unwrap_or("?")
}

fn message(page: &[u8]) -> [u8; 8 + 136] {
    let mut m = [0u8; 8 + 136];
    m[..8].copy_from_slice(&MAGIC);
    m[8..].copy_from_slice(&page[SIGNED]);
    m
}

/// Checks the header page: magic, zero padding, a trusted key, the signature, sane lengths.
pub fn header(page: &[u8], trusted: &[[u8; 32]]) -> Result<Header, Error> {
    if page.len() < HEADER || page[..8] != MAGIC || page[SIGNED.end..HEADER].iter().any(|&b| b != 0)
    {
        return Err(Error::Format);
    }
    let key: [u8; 32] = page[KEY].try_into().unwrap();
    if !trusted.contains(&key) {
        return Err(Error::Untrusted);
    }
    let sig = Signature::from_bytes(&page[SIG].try_into().unwrap());
    VerifyingKey::from_bytes(&key)
        .and_then(|k| k.verify_strict(&message(page), &sig))
        .map_err(|_| Error::Signature)?;
    let u64_at = |r: core::ops::Range<usize>| u64::from_le_bytes(page[r].try_into().unwrap());
    let h = Header {
        key,
        version: page[VERSION].try_into().unwrap(),
        boot_len: u64_at(BOOT_LEN),
        boot_sha256: page[BOOT_SHA].try_into().unwrap(),
        sys_len: u64_at(SYS_LEN),
        sys_sha256: page[SYS_SHA].try_into().unwrap(),
        sys_blocks: u64_at(SYS_BLOCKS),
        platform: page[PLATFORM].try_into().unwrap(),
    };
    if h.boot_len == 0 || !h.sys_len.is_multiple_of(RECORD as u64) || h.sys_blocks == 0 {
        return Err(Error::Format);
    }
    Ok(h)
}

/// A part's check, fed its bytes in pieces: their SHA-256 must be the header's.
pub struct Part {
    sha: Sha256,
    want: [u8; 32],
    left: u64,
}

impl Part {
    pub fn boot(h: &Header) -> Part {
        Part {
            sha: Sha256::new(),
            want: h.boot_sha256,
            left: h.boot_len,
        }
    }

    pub fn sys(h: &Header) -> Part {
        Part {
            sha: Sha256::new(),
            want: h.sys_sha256,
            left: h.sys_len,
        }
    }

    /// Hashes `bytes`, at most what is left of the part; returns how many were taken.
    pub fn update(&mut self, bytes: &[u8]) -> usize {
        let n = (self.left.min(bytes.len() as u64)) as usize;
        self.sha.update(&bytes[..n]);
        self.left -= n as u64;
        n
    }

    pub fn finish(self) -> Result<(), Error> {
        let got: [u8; 32] = self.sha.finalize().into();
        if self.left != 0 || got != self.want {
            return Err(Error::Contents);
        }
        Ok(())
    }
}

/// The block number of a system record, if it lies within the slot.
pub fn record_block(record: &[u8], h: &Header) -> Result<u64, Error> {
    let n = u32::from_le_bytes(record[..4].try_into().map_err(|_| Error::Format)?) as u64;
    if record.len() != RECORD || n >= h.sys_blocks {
        return Err(Error::Contents);
    }
    Ok(n)
}

/// The header page for a bundle of `boot` and the system `records`, signed with `secret`.
pub fn sign(
    version: &str,
    platform: &str,
    boot: &[u8],
    records: &[u8],
    sys_blocks: u64,
    secret: &[u8; 32],
) -> [u8; HEADER] {
    let key = SigningKey::from_bytes(secret);
    let mut h = [0u8; HEADER];
    h[..8].copy_from_slice(&MAGIC);
    h[KEY].copy_from_slice(key.verifying_key().as_bytes());
    let v = version.as_bytes();
    h[VERSION][..v.len().min(32)].copy_from_slice(&v[..v.len().min(32)]);
    h[BOOT_LEN].copy_from_slice(&(boot.len() as u64).to_le_bytes());
    h[BOOT_SHA].copy_from_slice(&Sha256::digest(boot));
    h[SYS_LEN].copy_from_slice(&(records.len() as u64).to_le_bytes());
    h[SYS_SHA].copy_from_slice(&Sha256::digest(records));
    h[SYS_BLOCKS].copy_from_slice(&sys_blocks.to_le_bytes());
    let p = platform.as_bytes();
    h[PLATFORM][..p.len().min(16)].copy_from_slice(&p[..p.len().min(16)]);
    let sig = key.sign(&message(&h));
    h[SIG].copy_from_slice(&sig.to_bytes());
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::vec::Vec;

    const SECRET: [u8; 32] = [7; 32];

    fn bundle() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let boot = std::vec![0x42u8; 5000];
        let mut records = Vec::new();
        for n in [0u32, 3] {
            records.extend_from_slice(&n.to_le_bytes());
            records.extend_from_slice(&[n as u8 + 1; BLOCK]);
        }
        let h = sign("0.7.0", "vbox", &boot, &records, 8, &SECRET);
        (h.to_vec(), boot, records)
    }

    fn trusted() -> [[u8; 32]; 1] {
        [SigningKey::from_bytes(&SECRET).verifying_key().to_bytes()]
    }

    #[test]
    fn a_signed_bundle_checks() {
        let (h, boot, records) = bundle();
        let h = header(&h, &trusted()).unwrap();
        assert_eq!(h.version(), "0.7.0");
        assert_eq!(h.platform(), "vbox");
        assert_eq!(h.sys_at(), (HEADER + 8192) as u64);
        let mut b = Part::boot(&h);
        assert_eq!(b.update(&boot[..100]) + b.update(&boot[100..]), boot.len());
        b.finish().unwrap();
        let mut s = Part::sys(&h);
        s.update(&records);
        s.finish().unwrap();
        assert_eq!(record_block(&records[RECORD..2 * RECORD], &h), Ok(3));
    }

    #[test]
    fn anything_altered_is_refused() {
        let (page, boot, records) = bundle();
        // Another signer.
        assert_eq!(header(&page, &[[1; 32]]), Err(Error::Untrusted));
        // A changed version (signed), or a byte after the signed fields.
        let mut p = page.clone();
        p[104] ^= 1;
        assert_eq!(header(&p, &trusted()), Err(Error::Signature));
        // The machine it is for is signed too.
        let mut p = page.clone();
        p[224] = b'q';
        assert_eq!(header(&p, &trusted()), Err(Error::Signature));
        let mut p = page.clone();
        p[300] = 1;
        assert_eq!(header(&p, &trusted()), Err(Error::Format));
        let h = header(&page, &trusted()).unwrap();
        // A changed byte of the boot image, or of the system records.
        let mut b = Part::boot(&h);
        let mut bad = boot.clone();
        bad[10] ^= 1;
        b.update(&bad);
        assert_eq!(b.finish(), Err(Error::Contents));
        let mut s = Part::sys(&h);
        s.update(&records[..RECORD]);
        assert_eq!(s.finish(), Err(Error::Contents)); // short
        // A record beyond the slot.
        let mut r = records[..RECORD].to_vec();
        r[..4].copy_from_slice(&9u32.to_le_bytes());
        assert_eq!(record_block(&r, &h), Err(Error::Contents));
    }

    #[test]
    fn older_versions_are_told_apart() {
        assert_eq!(not_older("0.7.0", "0.6.0"), Some(true));
        assert_eq!(not_older("0.6.0", "0.6.0"), Some(true));
        assert_eq!(not_older("0.6.0", "0.7.0"), Some(false));
        assert_eq!(not_older("0.6.10", "0.6.9"), Some(true));
        assert_eq!(not_older("1.0.0", "0.99.99"), Some(true));
        assert_eq!(not_older("0.7.0-rc.1", "0.7.0"), Some(false));
        assert_eq!(not_older("0.7.0", "0.7.0-rc.1"), Some(true));
        assert_eq!(not_older("0.7.0+test", "0.7.0"), Some(true));
        assert_eq!(not_older("test-0.0.1", "0.6.0"), None);
        assert_eq!(not_older("0.7", "0.6.0"), None);
        assert_eq!(not_older("0.7.0.1", "0.6.0"), None);
        assert_eq!(not_older("0.7.0", "dev"), None);
    }
}
