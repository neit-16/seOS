//! Blocks frames to and from the networks of a list: one `address/prefix` a line (IPv4 or
//! IPv6), `#` comments. A country's list of networks blocks that country.
//!
//! `fw plugin load block.wasm /etc/fw/blocked.txt`
#![no_std]

use netfilter::{Addr, DROP, PASS, Packet};

const MAX: usize = 4096;
static mut NETS: [(Addr, u8); MAX] = [([0; 16], 0); MAX];
static mut COUNT: usize = 0;

fn configure(text: &str) -> bool {
    let mut n = 0;
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let Some(net) = netfilter::cidr(line) else {
            netfilter::log("block: a line is not address/prefix");
            return false;
        };
        if n == MAX {
            netfilter::log("block: more than 4096 networks");
            return false;
        }
        // SAFETY: one call at a time (the host's).
        unsafe { NETS[n] = net };
        n += 1;
    }
    // SAFETY: as above.
    unsafe { COUNT = n };
    true
}

fn decide(p: &Packet, _now_us: u64) -> u8 {
    // SAFETY: as in `configure`.
    let nets: &[(Addr, u8); MAX] = unsafe { &*core::ptr::addr_of!(NETS) };
    // SAFETY: as above.
    let nets = &nets[..unsafe { COUNT }];
    if p.proto != 0 && nets.iter().any(|n| netfilter::in_net(p.remote(), n)) {
        DROP
    } else {
        PASS
    }
}

netfilter::export!(configure, decide);
