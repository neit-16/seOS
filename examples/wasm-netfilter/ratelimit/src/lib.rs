//! At most N frames a second from each remote address (those in; frames out pass); the rest
//! are dropped. The config is N (default 100). Up to 256 addresses are followed; a new one
//! takes the place of the one seen longest ago.
//!
//! `fw plugin load ratelimit.wasm /etc/fw/rate.txt`
#![no_std]

use netfilter::{Addr, DROP, IN, PASS, Packet};

const SLOTS: usize = 256;
/// An address, the second it is counting, how many frames in it.
static mut TABLE: [(Addr, u64, u32); SLOTS] = [([0; 16], 0, 0); SLOTS];
static mut LIMIT: u32 = 100;

fn configure(text: &str) -> bool {
    match text.trim().parse::<u32>() {
        Ok(n) if n > 0 => {
            // SAFETY: one call at a time (the host's).
            unsafe { LIMIT = n };
            true
        }
        _ => false,
    }
}

fn decide(p: &Packet, now_us: u64) -> u8 {
    if p.dir != IN || p.proto == 0 {
        return PASS;
    }
    let second = now_us / 1_000_000;
    // SAFETY: as in `configure`.
    let table = unsafe { &mut *core::ptr::addr_of_mut!(TABLE) };
    let i = match table.iter().position(|e| e.0 == *p.remote() && e.1 != 0) {
        Some(i) => i,
        None => {
            let oldest = (0..SLOTS).min_by_key(|&i| table[i].1).unwrap_or(0);
            table[oldest] = (*p.remote(), second, 0);
            oldest
        }
    };
    let e = &mut table[i];
    if e.1 != second {
        (e.1, e.2) = (second, 0);
    }
    e.2 += 1;
    // SAFETY: as above.
    if e.2 > unsafe { LIMIT } { DROP } else { PASS }
}

netfilter::export!(configure, decide);
