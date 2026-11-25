//! ADR-44: packet-filter plugins. While one is attached, frames in (after the
//! `fw` rules) and out (before the card) wait here; batches of their first 128 bytes go to the
//! plugin's process through its session page (`abi::net::FILTER_WAIT`), and its verdicts send
//! them on, drop them, or send them on and log them.
//!
//! A plugin that ends, is detached, or does not answer a batch within `TIMEOUT_US` costs only
//! its default: frames pass (or, `--fail closed`, are dropped) and `net` says so in its log.

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use abi::net::filter::{self, Header, Record};

use crate::nic::Nic;

/// How long a plugin may take over a batch before its frames get the default.
pub const TIMEOUT_US: u64 = 100_000;
/// Frames waiting for the plugin at most; more get the default at once.
const HELD_MAX: usize = 1024;
/// At most this many log lines each `LOG_WINDOW_US` (marked frames, timeouts, overflow).
const LOG_LINES: u32 = 10;
const LOG_WINDOW_US: u64 = 10_000_000;

pub struct Filter {
    /// The plugin host's client index (its badge's), and its PID (for `fw plugin list`).
    pub client: u64,
    pub pid: u64,
    /// `--fail closed`: the default drops instead of passing.
    pub fail_closed: bool,
    /// Frames not handed to the plugin yet: direction, the frame.
    held: VecDeque<(u8, Vec<u8>)>,
    /// The batch the plugin has: its number and when it went.
    batch: Vec<(u8, Vec<u8>)>,
    seq: u32,
    sent_at: Option<u64>,
    seen: u64,
    passed: u64,
    dropped: u64,
    marked: u64,
    defaulted: u64,
    timeouts: u64,
    window: u64,
    logged: u32,
}

impl Filter {
    pub fn new(client: u64, pid: u64, fail_closed: bool) -> Filter {
        Filter {
            client,
            pid,
            fail_closed,
            held: VecDeque::new(),
            batch: Vec::new(),
            seq: 0,
            sent_at: None,
            seen: 0,
            passed: 0,
            dropped: 0,
            marked: 0,
            defaulted: 0,
            timeouts: 0,
            window: 0,
            logged: 0,
        }
    }

    /// A log line, unless `LOG_LINES` were written in the last `LOG_WINDOW_US`.
    fn log(&mut self, what: core::fmt::Arguments) {
        let now = libos::now().as_micros() as u64;
        if now >= self.window + LOG_WINDOW_US {
            (self.window, self.logged) = (now, 0);
        }
        if self.logged < LOG_LINES {
            self.logged += 1;
            libos::eprintln!("net: fw plugin: {what}");
        }
    }

    pub fn status(&self) -> alloc::string::String {
        alloc::format!(
            "plugin: pid {}, on failure: {}\nframes: {} seen, {} passed, {} dropped, {} marked, \
             {} given the default\nbatches timed out: {}\nwaiting: {}\n",
            self.pid,
            if self.fail_closed { "drop" } else { "pass" },
            self.seen,
            self.passed,
            self.dropped,
            self.marked,
            self.defaulted,
            self.timeouts,
            self.held.len() + self.batch.len(),
        )
    }
}

/// A frame's summary for the log: protocol, addresses and ports.
fn summary(dir: u8, frame: &[u8]) -> alloc::string::String {
    let way = if dir == filter::IN { "in" } else { "out" };
    match firewall::inspect(frame) {
        Some(p) => alloc::format!(
            "{way} {} {}:{} -> {}:{}",
            p.proto,
            p.src,
            p.sport,
            p.dst,
            p.dport
        ),
        None => alloc::format!("{way} ({} bytes)", frame.len()),
    }
}

impl Nic {
    /// Whether a plugin is attached: frames then wait for it.
    pub fn filtering(&self) -> bool {
        self.filter.borrow().is_some()
    }

    /// A frame for the plugin; past `HELD_MAX` waiting, it gets the default at once.
    pub fn filter_hold(&self, dir: u8, frame: &[u8]) {
        let mut f = self.filter.borrow_mut();
        let Some(f) = f.as_mut() else { return };
        f.seen += 1;
        if f.held.len() < HELD_MAX {
            f.held.push_back((dir, frame.to_vec()));
            return;
        }
        f.defaulted += 1;
        let pass = !f.fail_closed;
        f.log(format_args!(
            "too many frames waiting; the default for {}",
            summary(dir, frame)
        ));
        if pass {
            self.send_on(dir, frame.to_vec());
        }
    }

    /// The next batch into `shm` (the plugin's session page), if frames wait and the last
    /// batch was answered: how many records.
    pub fn filter_batch(&self, shm: &mut [u8]) -> Option<usize> {
        let mut f = self.filter.borrow_mut();
        let f = f.as_mut()?;
        if f.held.is_empty() || !f.batch.is_empty() {
            return None;
        }
        let n = f.held.len().min(filter::MAX);
        f.batch = f.held.drain(..n).collect();
        f.seq = f.seq.wrapping_add(1);
        let now = libos::now().as_micros() as u64;
        f.sent_at = Some(now);
        let header = Header {
            count: n as u32,
            seq: f.seq,
            now_us: now,
        };
        let size = core::mem::size_of::<Header>();
        // SAFETY: plain repr(C) data; the page holds `MAX` records after the header.
        unsafe { shm.as_mut_ptr().cast::<Header>().write_unaligned(header) };
        for (i, (dir, frame)) in f.batch.iter().enumerate() {
            let mut r = Record {
                dir: *dir,
                verdict: filter::PASS,
                len: frame.len().min(u16::MAX as usize) as u16,
                _pad: 0,
                head: [0; filter::HEAD],
            };
            let k = frame.len().min(filter::HEAD);
            r.head[..k].copy_from_slice(&frame[..k]);
            let at = size + i * core::mem::size_of::<Record>();
            // SAFETY: as above; `i < MAX`.
            unsafe { shm.as_mut_ptr().add(at).cast::<Record>().write_unaligned(r) };
        }
        Some(n)
    }

    /// The plugin's verdicts on batch `seq` (`count` records judged, in `shm`); records it did
    /// not judge get the default. An answer to a batch that timed out is ignored.
    pub fn filter_verdicts(&self, shm: &[u8], seq: u32, count: usize) {
        let batch = {
            let mut f = self.filter.borrow_mut();
            let Some(f) = f.as_mut() else { return };
            if f.batch.is_empty() || seq != f.seq {
                return;
            }
            f.sent_at = None;
            core::mem::take(&mut f.batch)
        };
        let size = core::mem::size_of::<Header>();
        for (i, (dir, frame)) in batch.into_iter().enumerate() {
            let verdict = if i < count {
                let at = size + i * core::mem::size_of::<Record>();
                // SAFETY: as in `filter_batch`.
                unsafe { shm.as_ptr().add(at).cast::<Record>().read_unaligned() }.verdict
            } else {
                u8::MAX
            };
            let pass = {
                let mut guard = self.filter.borrow_mut();
                let Some(f) = guard.as_mut() else { return };
                match verdict {
                    filter::PASS => {
                        f.passed += 1;
                        true
                    }
                    filter::MARK => {
                        f.marked += 1;
                        let what = summary(dir, &frame);
                        f.log(format_args!("marked {what}"));
                        true
                    }
                    filter::DROP => {
                        f.dropped += 1;
                        false
                    }
                    _ => {
                        f.defaulted += 1;
                        !f.fail_closed
                    }
                }
            };
            if pass {
                self.send_on(dir, frame);
            }
        }
    }

    /// A batch the plugin has not answered in `TIMEOUT_US` gets the default.
    pub fn filter_timeout(&self, now: u64) {
        let late = {
            let mut f = self.filter.borrow_mut();
            let Some(f) = f.as_mut() else { return };
            if !f.sent_at.is_some_and(|t| now >= t + TIMEOUT_US) {
                return;
            }
            f.sent_at = None;
            f.timeouts += 1;
            let n = f.batch.len();
            f.log(format_args!(
                "no answer in {} ms; the default for {n} frames",
                TIMEOUT_US / 1000
            ));
            f.defaulted += n as u64;
            (!f.fail_closed).then(|| core::mem::take(&mut f.batch))
        };
        if let Some(late) = late {
            for (dir, frame) in late {
                self.send_on(dir, frame);
            }
        } else if let Some(f) = self.filter.borrow_mut().as_mut() {
            f.batch.clear();
        }
    }

    /// When `net` must look again: the batch's deadline.
    pub fn filter_deadline(&self) -> Option<u64> {
        self.filter
            .borrow()
            .as_ref()
            .and_then(|f| f.sent_at)
            .map(|t| t + TIMEOUT_US)
    }

    /// The plugin goes (`why`): what it held gets the default.
    pub fn filter_detach(&self, why: &str) {
        let Some(mut f) = self.filter.borrow_mut().take() else {
            return;
        };
        let waiting: Vec<(u8, Vec<u8>)> = f.batch.drain(..).chain(f.held.drain(..)).collect();
        libos::eprintln!(
            "net: fw plugin (pid {}): {why}; {} frames waiting get the default ({})",
            f.pid,
            waiting.len(),
            if f.fail_closed { "dropped" } else { "passed" }
        );
        if !f.fail_closed {
            for (dir, frame) in waiting {
                self.send_on(dir, frame);
            }
        }
    }

    /// A frame the plugin let through: in, to the stack; out, to the card.
    fn send_on(&self, dir: u8, mut frame: Vec<u8>) {
        if dir == filter::IN {
            self.passed_in.borrow_mut().push_back(frame);
        } else {
            self.put_out(&mut frame);
        }
    }
}
