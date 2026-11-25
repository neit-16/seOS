//! Counts frames, each way and by protocol, and logs the counts every 10 s of traffic
//! (`/var/log/fw-plugin.log`). Passes everything; with the config `mark tcp PORT`, marks the
//! TCP frames to or from that port (`net` logs them).
//!
//! `fw plugin load count.wasm`
#![no_std]

use core::fmt::Write;

use netfilter::{IN, MARK, PASS, Packet};

/// In and out: TCP, UDP, ICMP, other.
static mut COUNTS: [[u64; 4]; 2] = [[0; 4]; 2];
static mut LAST_LOG: u64 = 0;
static mut MARK_PORT: u16 = 0;

fn configure(text: &str) -> bool {
    let words: [&str; 3] = {
        let mut w = text.split_whitespace();
        [w.next().unwrap_or(""), w.next().unwrap_or(""), w.next().unwrap_or("")]
    };
    match words {
        ["mark", "tcp", port] => match port.parse::<u16>() {
            Ok(p) => {
                // SAFETY: one call at a time (the host's).
                unsafe { MARK_PORT = p };
                true
            }
            Err(_) => false,
        },
        _ => false,
    }
}

fn decide(p: &Packet, now_us: u64) -> u8 {
    let kind = match p.proto {
        6 => 0,
        17 => 1,
        1 | 58 => 2,
        _ => 3,
    };
    // SAFETY: as in `configure`.
    let (counts, last, port) = unsafe {
        (
            &mut *core::ptr::addr_of_mut!(COUNTS),
            &mut *core::ptr::addr_of_mut!(LAST_LOG),
            MARK_PORT,
        )
    };
    counts[if p.dir == IN { 0 } else { 1 }][kind] += 1;
    if now_us >= *last + 10_000_000 {
        *last = now_us;
        let mut l = netfilter::Line::new();
        let [i, o] = *counts;
        let _ = write!(
            l,
            "count: in tcp {} udp {} icmp {} other {}; out tcp {} udp {} icmp {} other {}",
            i[0], i[1], i[2], i[3], o[0], o[1], o[2], o[3]
        );
        netfilter::log(l.text());
    }
    if port != 0 && p.proto == 6 && (p.sport == port || p.dport == port) {
        MARK
    } else {
        PASS
    }
}

netfilter::export!(configure, decide);
