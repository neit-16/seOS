//! The A/B disk's slots' state (ADR-64): which slot runs, which one is being tried
//! and how many tries it has left, which hold a whole system. It lives on the raw `seos-state`
//! partition (ADR-62) as two copies, at bytes 0 and 4096, written in turn: the copy with the
//! highest sequence number and a good checksum wins, so a power cut while writing one leaves
//! the other. No dependency, no I/O: `boot/chooser` (UEFI), `fs`, `svcmgr` and `update` share it.
//!
//! A record (little-endian):
//! - 0..8   magic `seOSslt1`
//! - 8..12  sequence number
//! - 12     the active slot (0 = A, 1 = B): the one that boots
//! - 13     the slot on trial, or 255
//! - 14     the trial's tries left
//! - 15     the slot the chooser started last, or 255
//! - 16..18 whether each slot holds a whole system
//! - 18..82 each slot's version (UTF-8, zero padded, 32 bytes)
//! - 82..86 CRC-32 of 0..82
#![no_std]

pub const MAGIC: [u8; 8] = *b"seOSslt1";
/// Bytes of a copy; the state partition holds two.
pub const COPY: usize = 4096;
/// The tries a new system gets before the chooser goes back to the active one.
pub const TRIES: u8 = 2;
const NONE: u8 = 255;
const LEN: usize = 82;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct State {
    pub seq: u32,
    pub active: u8,
    pub trying: Option<u8>,
    pub tries: u8,
    pub booted: Option<u8>,
    pub valid: [bool; 2],
    pub version: [[u8; 32]; 2],
}

/// A fresh disk (no record yet): slot A holds the system.
impl Default for State {
    fn default() -> State {
        State {
            seq: 0,
            active: 0,
            trying: None,
            tries: 0,
            booted: None,
            valid: [true, false],
            version: [[0; 32]; 2],
        }
    }
}

pub fn name(slot: u8) -> char {
    if slot == 0 { 'A' } else { 'B' }
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in bytes {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

fn slot(b: u8) -> Option<u8> {
    (b < 2).then_some(b)
}

fn decode(c: &[u8]) -> Option<State> {
    if c.len() < LEN + 4
        || c[..8] != MAGIC
        || crc32(&c[..LEN]) != u32::from_le_bytes(c[LEN..LEN + 4].try_into().unwrap())
    {
        return None;
    }
    Some(State {
        seq: u32::from_le_bytes(c[8..12].try_into().unwrap()),
        active: slot(c[12])?,
        trying: slot(c[13]),
        tries: c[14],
        booted: slot(c[15]),
        valid: [c[16] == 1, c[17] == 1],
        version: [c[18..50].try_into().unwrap(), c[50..82].try_into().unwrap()],
    })
}

impl State {
    /// The state from the partition's first `2 * COPY` bytes: the newest good copy, or a fresh
    /// disk's.
    pub fn load(both: &[u8]) -> State {
        let a = both.get(..COPY).and_then(decode);
        let b = both.get(COPY..2 * COPY).and_then(decode);
        match (a, b) {
            (Some(a), Some(b)) => {
                if (b.seq.wrapping_sub(a.seq) as i32) > 0 {
                    b
                } else {
                    a
                }
            }
            (a, b) => a.or(b).unwrap_or_default(),
        }
    }

    /// The next copy to write: its byte offset in the partition and its bytes. The sequence
    /// number goes up; the copies take turns, so the other one stays as it was.
    pub fn store(&mut self) -> (usize, [u8; COPY]) {
        self.seq = self.seq.wrapping_add(1);
        let mut c = [0u8; COPY];
        c[..8].copy_from_slice(&MAGIC);
        c[8..12].copy_from_slice(&self.seq.to_le_bytes());
        c[12] = self.active;
        c[13] = self.trying.unwrap_or(NONE);
        c[14] = self.tries;
        c[15] = self.booted.unwrap_or(NONE);
        c[16] = self.valid[0] as u8;
        c[17] = self.valid[1] as u8;
        c[18..50].copy_from_slice(&self.version[0]);
        c[50..82].copy_from_slice(&self.version[1]);
        let crc = crc32(&c[..LEN]);
        c[LEN..LEN + 4].copy_from_slice(&crc.to_le_bytes());
        ((self.seq % 2) as usize * COPY, c)
    }

    /// The system running now: the slot the chooser started (or the active one, on a disk it
    /// never started; `fs` mounts that slot's system).
    pub fn running(&self) -> u8 {
        self.booted.unwrap_or(self.active)
    }

    /// The chooser: the slot to start. A slot on trial with tries left takes one; otherwise the
    /// active slot, or the other if the active one is not whole.
    pub fn choose(&mut self) -> u8 {
        let s = match self.trying {
            Some(t) if self.tries > 0 && self.valid[t as usize] => {
                self.tries -= 1;
                t
            }
            _ if !self.valid[self.active as usize] && self.valid[1 - self.active as usize] => {
                1 - self.active
            }
            _ => self.active,
        };
        self.booted = Some(s);
        s
    }

    /// The chooser: the firmware refused `slot`'s image. A trial ends there; the slot to start
    /// instead, if there is one.
    pub fn refused(&mut self, slot: u8) -> Option<u8> {
        if self.trying == Some(slot) {
            self.tries = 0;
        }
        let other = 1 - slot;
        let next = if slot != self.active {
            self.active
        } else if self.valid[other as usize] {
            other
        } else {
            return None;
        };
        self.booted = Some(next);
        Some(next)
    }

    /// The running slot is on trial (started from it, not confirmed yet).
    pub fn on_trial(&self) -> bool {
        self.trying.is_some() && self.trying == self.booted
    }

    /// The trial is over: the running system booted well. It becomes the active one.
    pub fn confirm(&mut self) -> bool {
        if !self.on_trial() {
            return false;
        }
        self.active = self.running();
        self.trying = None;
        self.tries = 0;
        true
    }

    /// A trial that ended without confirming: the slot still on trial, its tries spent, and
    /// another one running.
    pub fn failed(&self) -> Option<u8> {
        self.trying
            .filter(|&t| self.tries == 0 && self.booted != Some(t))
    }

    /// `slot` is about to be written: not whole until `trial`.
    pub fn writing(&mut self, slot: u8) {
        self.valid[slot as usize] = false;
        if self.trying == Some(slot) {
            self.trying = None;
            self.tries = 0;
        }
    }

    /// `slot` holds a whole system (`version`, if given): the chooser tries it next.
    pub fn trial(&mut self, slot: u8, version: Option<&str>) {
        self.valid[slot as usize] = true;
        if let Some(v) = version {
            self.set_version(slot, v);
        }
        self.trying = Some(slot);
        self.tries = TRIES;
    }

    pub fn set_version(&mut self, slot: u8, v: &str) {
        let v = v.as_bytes();
        let n = v.len().min(32);
        self.version[slot as usize] = [0; 32];
        self.version[slot as usize][..n].copy_from_slice(&v[..n]);
    }

    pub fn version(&self, slot: u8) -> &str {
        let v = &self.version[slot as usize];
        let n = v.iter().position(|&b| b == 0).unwrap_or(32);
        core::str::from_utf8(&v[..n]).unwrap_or("?")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes `s` into `disk` as the next copy, as `fs` would.
    fn save(s: &mut State, disk: &mut [u8]) {
        let (at, c) = s.store();
        disk[at..at + COPY].copy_from_slice(&c);
    }

    #[test]
    fn crc_is_crc32() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    }

    #[test]
    fn a_fresh_disk_runs_a() {
        let mut s = State::load(&[0u8; 2 * COPY]);
        assert_eq!(s, State::default());
        assert_eq!(s.choose(), 0);
        assert_eq!(s.running(), 0);
    }

    #[test]
    fn update_then_confirm_then_back() {
        let mut disk = [0u8; 2 * COPY];
        let mut s = State::load(&disk);
        // update apply, running A: B written, then tried.
        s.writing(1);
        save(&mut s, &mut disk);
        s.trial(1, Some("0.7.0"));
        save(&mut s, &mut disk);
        // The chooser.
        let mut s = State::load(&disk);
        assert_eq!(s.choose(), 1);
        assert_eq!(s.tries, TRIES - 1);
        save(&mut s, &mut disk);
        // svcmgr, a minute later.
        let mut s = State::load(&disk);
        assert!(s.on_trial() && s.confirm());
        assert_eq!((s.active, s.trying), (1, None));
        save(&mut s, &mut disk);
        let mut s = State::load(&disk);
        assert_eq!(s.choose(), 1);
        assert_eq!(s.version(1), "0.7.0");
        // update rollback: A again, tried first.
        s.trial(0, None);
        assert_eq!(s.choose(), 0);
        assert!(s.confirm());
        assert_eq!(s.active, 0);
    }

    #[test]
    fn a_trial_without_confirming_goes_back() {
        let mut s = State::default();
        s.trial(1, Some("0.7.0"));
        for _ in 0..TRIES {
            assert_eq!(s.choose(), 1); // each boot hangs or resets before svcmgr confirms
        }
        assert_eq!(s.choose(), 0);
        assert!(!s.on_trial() && !s.confirm());
        assert_eq!(s.failed(), Some(1));
        assert_eq!(s.active, 0);
    }

    #[test]
    fn a_refused_image_ends_its_trial() {
        let mut s = State::default();
        s.trial(1, None);
        assert_eq!(s.choose(), 1);
        assert_eq!(s.refused(1), Some(0));
        assert_eq!((s.tries, s.booted, s.failed()), (0, Some(0), Some(1)));
        // The active one refused: the other, if whole.
        assert_eq!(s.refused(0), Some(1));
        s.valid[1] = false;
        assert_eq!(s.refused(0), None);
    }

    #[test]
    fn a_slot_being_written_is_never_started() {
        let mut s = State::default();
        s.trial(1, None);
        s.writing(1);
        assert_eq!((s.trying, s.choose()), (None, 0));
        // The active slot itself not whole (the other one ran when it was written).
        let mut s = State {
            active: 1,
            valid: [true, false],
            ..State::default()
        };
        assert_eq!(s.choose(), 0);
    }

    #[test]
    fn a_torn_copy_leaves_the_other() {
        let mut disk = [0u8; 2 * COPY];
        let mut s = State::default();
        save(&mut s, &mut disk); // seq 1, copy 1
        s.trial(1, None);
        let (at, c) = s.store(); // seq 2, copy 0: cut in the middle
        disk[at..at + 40].copy_from_slice(&c[..40]);
        let back = State::load(&disk);
        assert_eq!((back.seq, back.trying), (1, None));
        // The sequence number wraps.
        let mut s = State {
            seq: u32::MAX,
            ..State::default()
        };
        save(&mut s, &mut disk);
        s.active = 1;
        save(&mut s, &mut disk);
        assert_eq!(State::load(&disk).active, 1);
    }
}
