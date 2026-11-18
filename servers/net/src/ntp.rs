//! SNTP (RFC 4330): one query once the network is up; the answer sets `devices`'
//! wall clock. Unauthenticated, like most systems' SNTP: someone on the path can set the time
//! (ADR-29). The request carries a random transmit time that the answer must echo, so an
//! off-path sender cannot.

use alloc::string::String;
use alloc::vec::Vec;
use core::net::Ipv4Addr;

use smoltcp::iface::SocketHandle;

use crate::resolver::Job;

/// Seconds from NTP's epoch (1900) to the Unix epoch.
const UNIX_EPOCH: u64 = 2_208_988_800;
pub const PORT: u16 = 123;
/// Attempts before keeping the RTC's time: 5, 10, 20 and 40 s.
pub const TRIES: u8 = 4;
pub const FIRST_WAIT_US: u64 = 5_000_000;
/// Tried in turn, one per attempt: a pool name can resolve to a server that does not answer.
pub const DEFAULT_SERVERS: &str = "time.cloudflare.com pool.ntp.org time.google.com";
/// The clock is asked again this often.
pub const RESYNC_US: u64 = 3_600_000_000;
/// Up to this far off, the clock is slewed (0.5 ms a second, `devices`); beyond, it is set.
pub const SLEW_MAX_US: u64 = 500_000;

pub struct Ntp {
    /// The servers to try in turn (DHCP's first), and the one this attempt uses.
    pub servers: Vec<String>,
    pub dhcp: Vec<String>,
    pub server: String,
    pub addr: Option<Ipv4Addr>,
    /// Resolving `server`'s name.
    pub job: Option<Job>,
    pub udp: Option<SocketHandle>,
    pub nonce: [u8; 8],
    /// When the request went out (µs since boot).
    pub sent: u64,
    /// When this attempt ends (µs since boot; 0 = not started).
    pub deadline: u64,
    pub tries: u8,
    /// When to ask again (µs since boot; 0 = now), and whether the clock was set once.
    pub next_sync: u64,
    pub synced: bool,
}

impl Ntp {
    pub fn new(servers: &str) -> Option<Ntp> {
        let servers: Vec<String> = servers
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        Some(Ntp {
            server: servers.first()?.clone(),
            servers,
            dhcp: Vec::new(),
            addr: None,
            job: None,
            udp: None,
            nonce: [0; 8],
            sent: 0,
            deadline: 0,
            tries: 0,
            next_sync: 0,
            synced: false,
        })
    }

    /// The servers in the order they are tried: DHCP's, then the configured ones.
    pub fn list(&self) -> Vec<String> {
        self.dhcp.iter().chain(&self.servers).cloned().collect()
    }
}

/// A client request: version 4, mode 3, `nonce` as the transmit time.
pub fn request(nonce: [u8; 8]) -> [u8; 48] {
    let mut p = [0u8; 48];
    p[0] = 4 << 3 | 3;
    p[40..48].copy_from_slice(&nonce);
    p
}

/// From a server's answer to `request(nonce)`: when it received the request and when it sent the
/// answer, in µs since the Unix epoch. `None` if it is not a usable answer.
// shortcut: NTP seconds wrap in 2036 (era 1); handle eras before then.
pub fn parse(p: &[u8], nonce: [u8; 8]) -> Option<(u64, u64)> {
    if p.len() < 48 || p[24..32] != nonce {
        return None;
    }
    let (leap, mode, stratum) = (p[0] >> 6, p[0] & 7, p[1]);
    if leap == 3 || mode != 4 || !(1..=15).contains(&stratum) {
        return None; // unsynchronised, not a server, or a kiss-o'-death
    }
    let time = |at: usize| {
        let secs = u32::from_be_bytes(p[at..at + 4].try_into().unwrap()) as u64;
        let frac = u32::from_be_bytes(p[at + 4..at + 8].try_into().unwrap()) as u64;
        Some(secs.checked_sub(UNIX_EPOCH)? * 1_000_000 + ((frac * 1_000_000) >> 32))
    };
    Some((time(32)?, time(40)?))
}

/// The time now (µs since the epoch), given the server's receive and transmit times and our own
/// send and receive times (µs since boot): its transmit time plus half the network's round trip.
pub fn now(server: (u64, u64), sent: u64, received: u64) -> u64 {
    let round_trip = (received - sent).saturating_sub(server.1.saturating_sub(server.0));
    server.1 + round_trip / 2
}
