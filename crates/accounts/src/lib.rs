//! Accounts, shared by `login` and `sshd`: `/etc/users` (root only:
//! `name:uid:gid:home:hash:flags`), Argon2id password checks, and the system log's audit lines.
#![no_std]

extern crate alloc;

use alloc::string::{String, ToString};
use alloc::vec::Vec;

pub const USERS: &str = "/etc/users";

#[derive(Clone)]
pub struct Account {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: String,
    pub hash: String,
    /// `change`: a new password must be chosen at the next login.
    pub flags: String,
}

/// Every account in `/etc/users` (empty if it cannot be read: not root).
pub fn load() -> Vec<Account> {
    libos::fs::read_to_string(USERS)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.starts_with('#') && !l.is_empty())
        .filter_map(|l| {
            let f: Vec<&str> = l.split(':').collect();
            Some(Account {
                name: f.first()?.to_string(),
                uid: f.get(1)?.parse().ok()?,
                gid: f.get(2)?.parse().ok()?,
                home: f.get(3)?.to_string(),
                hash: f.get(4)?.to_string(),
                flags: f.get(5).unwrap_or(&"-").to_string(),
            })
        })
        .collect()
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| alloc::format!("{b:02x}")).collect()
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

/// Argon2's working memory (`m` KiB), kept between checks: a long-running program (`sshd`,
///) asking for 8 MiB anew each time ran out of its 16 MiB after the first.
struct Memory(core::cell::RefCell<Vec<argon2::Block>>);
// SAFETY: seOS programs are single-threaded.
unsafe impl Sync for Memory {}
static MEMORY: Memory = Memory(core::cell::RefCell::new(Vec::new()));

/// Argon2id of `password` with `salt`: `m` KiB of memory, `t` passes, 32 bytes.
pub fn argon(m: u32, t: u32, password: &str, salt: &[u8]) -> Option<[u8; 32]> {
    let params = argon2::Params::new(m, t, 1, Some(32)).ok()?;
    let blocks = params.block_count();
    let a = argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params);
    let mut memory = MEMORY.0.borrow_mut();
    if memory.len() < blocks {
        let more = blocks - memory.len();
        memory.try_reserve_exact(more).ok()?;
        memory.resize(blocks, argon2::Block::default());
    }
    let mut out = [0u8; 32];
    a.hash_password_into_with_memory(password.as_bytes(), salt, &mut out, &mut memory[..blocks])
        .ok()?;
    Some(out)
}

/// Checks `password` against a stored hash, in constant time for the comparison.
pub fn verify(stored: &str, password: &str) -> bool {
    check(stored, password) == Ok(true)
}

/// Like `verify`, but says why it could not check: a hash in an unknown form, or Argon2 could
/// not run (its 8 MiB of memory).
pub fn check(stored: &str, password: &str) -> Result<bool, &'static str> {
    let parts: Vec<&str> = stored.split('$').collect();
    let [algo, params, salt, want] = parts[..] else {
        return Err("hash format");
    };
    if algo != "argon2id" {
        return Err("hash algorithm");
    }
    let get = |key: &str| {
        params
            .split(',')
            .find_map(|p| p.strip_prefix(key)?.strip_prefix('='))
            .and_then(|v| v.parse::<u32>().ok())
    };
    let (Some(m), Some(t), Some(salt), Some(want)) = (get("m"), get("t"), unhex(salt), unhex(want))
    else {
        return Err("hash parameters");
    };
    let got = argon(m, t, password, &salt).ok_or("argon2 failed (memory?)")?;
    Ok(
        want.len() == got.len()
            && want.iter().zip(&got).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0,
    )
}

/// A line in the system log, if the log exists: `fs` creates it with the right owner
/// and mode, so a missing one is not created here.
pub fn audit(what: core::fmt::Arguments) {
    const LOG: &str = "/var/log/system.log";
    if libos::fs::metadata(LOG).is_ok()
        && let Ok(mut f) = libos::fs::File::append(LOG)
    {
        let ms = libos::now().as_millis();
        let line = alloc::format!("[{:>6}.{:03}] NOTICE {what}\n", ms / 1000, ms % 1000);
        let _ = f.write_all(line.as_bytes());
    }
}

#[cfg(test)]
mod tests {}
