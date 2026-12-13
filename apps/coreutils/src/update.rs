//! `update` (ADR-63; ADR-64): remote updates of the A/B disk (ADR-62).
//! - `verify <bundle>` checks a bundle before a byte of it is written: a trusted signer, the
//!   header's signature, then each part against its SHA-256, read a piece at a time.
//! - `apply <bundle>` checks it, marks the slot not running as being written, writes the
//!   bundle there (checking it again as it goes), reads it back, puts that slot on trial and
//!   restarts. The chooser tries it twice at most; `svcmgr` confirms it a minute after a good
//!   start, else the chooser goes back.
//! - `fetch <url>` downloads a bundle (`/bin/fetch`), then applies it.
//! - `rollback` puts the other slot, if whole, on trial; `status` shows both slots.
//!
//! The trusted key is built in (`SEOS_UPDATE_KEY`): this program is on the read-only system
//! slot, which only an update replaces.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use abi::fs::{SLOT_BOOT, SLOT_SYS};
use libos::fs::{File, slot_read, slot_state, slot_write, store_slot_state};
use libos::{eprintln, println};
use slots::name;
use update::{BLOCK, Error, HEADER, Header, Part, RECORD, header, record_block};

use crate::{fail, usage};

/// Bytes per `fs` slot request (its session region).
const CHUNK: usize = 64 << 10;
/// Where `update fetch` downloads to (removed once applied).
const FETCHED: &str = "/var/update.upd";

/// The running system's version (built into this program, which is on its slot).
fn running_version() -> &'static str {
    option_env!("SEOS_VERSION").unwrap_or("dev")
}

/// the kind of machine (`VARIANT_ID` in the running slot's os-release).
fn machine() -> String {
    libos::fs::read("/usr/lib/os-release")
        .ok()
        .and_then(|b| {
            String::from_utf8_lossy(&b)
                .lines()
                .find_map(|l| l.strip_prefix("VARIANT_ID=").map(String::from))
        })
        .unwrap_or_else(|| String::from("unknown"))
}

fn why(e: &Error) -> &'static str {
    match e {
        Error::Format => "not an update bundle",
        Error::Untrusted => "signed with a key this system does not trust",
        Error::Signature => "its signature does not match",
        Error::Contents => "its contents are not what it signed",
    }
}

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
        ["status"] => status(),
        ["apply", path] => apply(path, false),
        ["apply", "--downgrade", path] => apply(path, true),
        ["rollback"] => rollback(),
        ["fetch", url] => {
            let code = libos::Command::new("/bin/fetch")
                .args(&["-o", FETCHED, *url])
                .spawn()
                .and_then(libos::wait);
            match code {
                Ok(0) => apply(FETCHED, false),
                Ok(c) => {
                    eprintln!("update: fetch {url} failed ({c})");
                    1
                }
                Err(e) => fail("update", "/bin/fetch", e),
            }
        }
        ["verify", path] => match verify(path) {
            Ok(Ok(h)) => {
                println!(
                    "update: {path}: seOS {} for {}, signed and whole (boot image {} bytes, system {} blocks of {})",
                    h.version(),
                    h.platform(),
                    h.boot_len,
                    h.sys_len / RECORD as u64,
                    h.sys_blocks
                );
                0
            }
            Ok(Err(e)) => {
                println!("update: {path}: refused: {}", why(&e));
                1
            }
            Err(e) => fail("update", path, e),
        },
        _ => usage(
            "update status | verify <bundle> | apply [--downgrade] <bundle> | fetch <url> | rollback",
        ),
    }
}

/// The slots' state, or why there is none (not root, or a disk without slots).
fn state() -> Result<slots::State, i64> {
    slot_state().map_err(|e| {
        if e == libos::Error::NotFound {
            eprintln!("update: this disk has no update slots (made before seOS 0.7)");
            1
        } else {
            fail("update", "the slots' state", e)
        }
    })
}

fn status() -> i64 {
    let st = match state() {
        Ok(s) => s,
        Err(code) => return code,
    };
    for s in 0..2u8 {
        let mut v = String::from(st.version(s));
        if v.is_empty() {
            v = String::from(if s == st.running() {
                running_version()
            } else {
                "?"
            });
        }
        let mut notes: Vec<String> = Vec::new();
        if s == st.running() {
            notes.push("running".into());
        }
        if s == st.active {
            notes.push("starts by default".into());
        }
        if st.on_trial() && st.running() == s {
            notes.push("on trial, not confirmed yet".into());
        } else if st.trying == Some(s) && st.tries > 0 {
            notes.push(alloc::format!(
                "tried at the next start, {} of {} tries left",
                st.tries,
                slots::TRIES
            ));
        }
        if st.failed() == Some(s) {
            notes.push("its trial failed".into());
        }
        if !st.valid[s as usize] {
            println!("slot {}: empty or partly written", name(s));
        } else {
            println!("slot {}: seOS {v} ({})", name(s), notes.join(", "));
        }
    }
    0
}

/// Restarts the machine to try the slot just put on trial.
fn restart(slot: u8) -> i64 {
    println!(
        "update: restarting to try slot {}: {} tries; svcmgr confirms it a minute after a good start",
        name(slot),
        slots::TRIES
    );
    eprintln!("update: reboot failed: {:?}", libos::sys::reboot());
    1
}

fn rollback() -> i64 {
    let mut st = match state() {
        Ok(s) => s,
        Err(code) => return code,
    };
    let other = 1 - st.running();
    if !st.valid[other as usize] {
        eprintln!(
            "update: slot {} holds no whole system to go back to",
            name(other)
        );
        return 1;
    }
    st.trial(other, None);
    if let Err(e) = store_slot_state(&mut st) {
        return fail("update", "the slots' state", e);
    }
    restart(other)
}

/// `downgrade`: an older bundle (or one whose version cannot be compared) is installed too.
fn apply(path: &str, downgrade: bool) -> i64 {
    let h = match verify(path) {
        Ok(Ok(h)) => h,
        Ok(Err(e)) => {
            println!("update: {path}: refused: {}", why(&e));
            return 1;
        }
        Err(e) => return fail("update", path, e),
    };
    // never a boot image for another kind of machine (its device tree is that
    // machine's: two failed tries, then back to this slot).
    let here = machine();
    if h.platform() != here {
        println!(
            "update: {path}: refused: a bundle for {}; this machine is {here}",
            h.platform()
        );
        return 1;
    }
    // never back to an older release unless asked (`update rollback` goes back to
    // the other slot without this).
    let (new, running) = (h.version(), running_version());
    match update::not_older(new, running) {
        Some(true) => {}
        _ if downgrade => {}
        Some(false) => {
            println!(
                "update: {path}: refused: seOS {new} is older than the running {running} (`update apply --downgrade` installs it anyway)"
            );
            return 1;
        }
        None => {
            println!(
                "update: {path}: refused: its version {new} cannot be compared with the running {running} (`update apply --downgrade` installs it anyway)"
            );
            return 1;
        }
    }
    let mut st = match state() {
        Ok(s) => s,
        Err(code) => return code,
    };
    let (run, target) = (st.running(), 1 - st.running());
    if st.version(run).is_empty() {
        st.set_version(run, running_version());
    }
    // A power cut from here on leaves the slot not whole: the chooser never starts it.
    st.writing(target);
    if let Err(e) = store_slot_state(&mut st) {
        return fail("update", "the slots' state", e);
    }
    println!(
        "update: seOS {} is signed and whole; writing it to slot {}",
        h.version(),
        name(target)
    );
    let started = libos::now();
    let blocks = match write(path, &h) {
        Ok(Ok(b)) => b,
        Ok(Err(e)) => {
            println!(
                "update: {path} changed while it was written ({}); slot {} left empty",
                why(&e),
                name(target)
            );
            return 1;
        }
        Err(e) => return fail("update", &alloc::format!("slot {}", name(target)), e),
    };
    match read_back(&h, &blocks) {
        Ok(true) => {}
        Ok(false) => {
            println!(
                "update: slot {} does not read back as written; left empty",
                name(target)
            );
            return 1;
        }
        Err(e) => return fail("update", &alloc::format!("slot {}", name(target)), e),
    }
    let mut st = match state() {
        Ok(s) => s,
        Err(code) => return code,
    };
    st.trial(target, Some(h.version()));
    if let Err(e) = store_slot_state(&mut st) {
        return fail("update", "the slots' state", e);
    }
    println!(
        "update: slot {} holds seOS {} (written and read back in {} ms)",
        name(target),
        h.version(),
        (libos::now() - started).as_millis()
    );
    if path == FETCHED {
        let _ = libos::fs::remove_file(FETCHED);
    }
    restart(target)
}

/// Writes the bundle's parts to the slot not running, hashing them again on the way (the
/// file may have changed since `verify`): the boot image, then the system slot block by
/// block, zeros between the records. The records' block numbers, for `read_back`.
fn write(path: &str, h: &Header) -> Result<Result<Vec<u32>, Error>, libos::Error> {
    let mut f = File::open(path)?;
    f.seek(HEADER as u64)?;
    let mut buf = vec![0u8; CHUNK];
    let mut boot = Part::boot(h);
    let mut at = 0u64;
    while at < h.boot_len {
        let want = ((h.boot_len - at) as usize).min(CHUNK);
        let n = read_full(&mut f, &mut buf[..want])?;
        if n < want {
            return Ok(Err(Error::Contents));
        }
        boot.update(&buf[..n]);
        let padded = n.next_multiple_of(BLOCK);
        buf[n..padded].fill(0);
        slot_write(SLOT_BOOT, at, &buf[..padded])?;
        at += n as u64;
    }
    if let Err(e) = boot.finish() {
        return Ok(Err(e));
    }
    f.seek(h.sys_at())?;
    let mut sys = Part::sys(h);
    let mut out = Run::default();
    let mut numbers = Vec::new();
    let mut record = vec![0u8; RECORD];
    let mut next = 0u64;
    for _ in 0..h.sys_len / RECORD as u64 {
        if read_full(&mut f, &mut record)? < RECORD {
            return Ok(Err(Error::Contents));
        }
        sys.update(&record);
        let n = match record_block(&record, h) {
            Ok(n) if n >= next => n,
            Ok(_) => return Ok(Err(Error::Contents)), // `xtask` writes them in order
            Err(e) => return Ok(Err(e)),
        };
        for z in next..n {
            out.put(z, &[0; BLOCK])?;
        }
        out.put(n, &record[4..])?;
        numbers.push(n as u32);
        next = n + 1;
    }
    for z in next..h.sys_blocks {
        out.put(z, &[0; BLOCK])?;
    }
    out.flush()?;
    Ok(sys.finish().map(|()| numbers))
}

/// Adjacent system blocks gathered into one `fs` request.
#[derive(Default)]
struct Run {
    first: u64,
    bytes: Vec<u8>,
}

impl Run {
    fn put(&mut self, n: u64, block: &[u8]) -> Result<(), libos::Error> {
        let end = self.first + (self.bytes.len() / BLOCK) as u64;
        if !self.bytes.is_empty() && (n != end || self.bytes.len() == CHUNK) {
            self.flush()?;
        }
        if self.bytes.is_empty() {
            self.first = n;
        }
        self.bytes.extend_from_slice(block);
        Ok(())
    }

    fn flush(&mut self) -> Result<(), libos::Error> {
        if !self.bytes.is_empty() {
            slot_write(SLOT_SYS, self.first * BLOCK as u64, &self.bytes)?;
            self.bytes.clear();
        }
        Ok(())
    }
}

/// Whether the slot holds what the header signed: the boot image, and the system records
/// rebuilt from the blocks `numbers`.
fn read_back(h: &Header, numbers: &[u32]) -> Result<bool, libos::Error> {
    let mut buf = vec![0u8; CHUNK];
    let mut boot = Part::boot(h);
    let mut at = 0u64;
    while at < h.boot_len {
        let n = ((h.boot_len - at) as usize).min(CHUNK);
        let padded = n.next_multiple_of(BLOCK);
        slot_read(SLOT_BOOT, at, &mut buf[..padded])?;
        boot.update(&buf[..n]);
        at += n as u64;
    }
    let mut sys = Part::sys(h);
    let mut i = 0;
    while i < numbers.len() {
        // A run of adjacent blocks, one request.
        let first = numbers[i];
        let mut k = 1;
        while i + k < numbers.len() && numbers[i + k] == first + k as u32 && k < CHUNK / BLOCK {
            k += 1;
        }
        slot_read(SLOT_SYS, first as u64 * BLOCK as u64, &mut buf[..k * BLOCK])?;
        for (j, block) in buf[..k * BLOCK].chunks(BLOCK).enumerate() {
            sys.update(&(first + j as u32).to_le_bytes());
            sys.update(block);
        }
        i += k;
    }
    Ok(boot.finish().is_ok() && sys.finish().is_ok())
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
