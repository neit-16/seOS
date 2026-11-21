//! The resolver: DNS over UDP to the configured servers, with search domains, a cache
//! that keeps answers for their TTL (and "no such name" for 30 s), CNAMEs followed, and `.local`
//! names asked by multicast DNS. A `Job` is one name being resolved; `Net` drives it with the
//! UDP socket it owns (one per job, closed when done).

use alloc::string::String;
use alloc::vec::Vec;

use smoltcp::iface::SocketHandle;
use smoltcp::wire::IpAddress;

/// At most this many names cached.
const CACHE: usize = 128;
/// "No such name" is kept this long (µs).
const NEGATIVE_US: u64 = 30_000_000;
/// TTLs are kept within these (seconds): a zero TTL would mean asking for every connection.
const MIN_TTL: u32 = 5;
const MAX_TTL: u32 = 86_400;
/// Each server is asked twice in turn before a name is given up.
const ROUNDS: usize = 2;

pub const MDNS_PORT: u16 = 5353;

pub struct Settings {
    /// From `/etc/resolver` (`nameserver = …`), before DHCP's and RDNSS's.
    pub servers: Vec<IpAddress>,
    pub search: Vec<String>,
    pub timeout_us: u64,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            servers: Vec::new(),
            search: Vec::new(),
            timeout_us: 2_000_000,
        }
    }
}

struct Entry {
    name: String,
    qtype: u16,
    addrs: Vec<IpAddress>,
    expires: u64,
}

#[derive(Default)]
pub struct Cache {
    entries: Vec<Entry>,
}

impl Cache {
    /// `Some(addresses)` (empty: known not to exist) while the entry is fresh.
    pub fn get(&mut self, name: &str, qtype: u16, now: u64) -> Option<Vec<IpAddress>> {
        self.entries.retain(|e| e.expires > now);
        self.entries
            .iter()
            .find(|e| e.qtype == qtype && e.name.eq_ignore_ascii_case(name))
            .map(|e| e.addrs.clone())
    }

    pub fn put(&mut self, name: &str, qtype: u16, addrs: Vec<IpAddress>, ttl_us: u64, now: u64) {
        self.entries
            .retain(|e| !(e.qtype == qtype && e.name.eq_ignore_ascii_case(name)));
        if self.entries.len() >= CACHE {
            // The entry that expires first goes.
            if let Some(i) = (0..self.entries.len()).min_by_key(|&i| self.entries[i].expires) {
                self.entries.swap_remove(i);
            }
        }
        self.entries.push(Entry {
            name: name.into(),
            qtype,
            addrs,
            expires: now + ttl_us,
        });
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

/// One name being resolved.
pub struct Job {
    /// The names to try in turn (the name, or it with each search domain).
    pub names: Vec<String>,
    pub name: usize,
    /// The record types still to ask for this name (AAAA first when IPv6 is routable).
    pub types: Vec<u16>,
    pub kind: usize,
    pub mdns: bool,
    /// Which server, in which round.
    pub server: usize,
    pub round: usize,
    pub udp: Option<SocketHandle>,
    pub id: u16,
    /// When the current question times out (µs since boot; 0: not asked yet).
    pub deadline: u64,
    pub found: Vec<IpAddress>,
}

impl Job {
    /// `ipv6`: also ask for IPv6 addresses (AAAA); `v6_first`: ask for them first, so they are
    /// tried first (only with a global IPv6 address of our own).
    pub fn new(name: &str, search: &[String], ipv6: bool, v6_first: bool) -> Job {
        let name = name.trim_end_matches('.');
        let mdns = name.to_ascii_lowercase().ends_with(".local");
        // A single label is tried with the search domains first, then as is.
        let mut names: Vec<String> = if !name.contains('.') && !mdns {
            search
                .iter()
                .map(|d| alloc::format!("{name}.{d}"))
                .collect()
        } else {
            Vec::new()
        };
        names.push(name.into());
        let types = match (ipv6, v6_first) {
            (true, true) => alloc::vec![dns::AAAA, dns::A],
            (true, false) => alloc::vec![dns::A, dns::AAAA],
            (false, _) => alloc::vec![dns::A],
        };
        Job {
            names,
            name: 0,
            types,
            kind: 0,
            mdns,
            server: 0,
            round: 0,
            udp: None,
            id: 0,
            deadline: 0,
            found: Vec::new(),
        }
    }

    pub fn current(&self) -> Option<(&str, u16)> {
        Some((self.names.get(self.name)?, *self.types.get(self.kind)?))
    }

    /// The current question is answered (or given up): the next type, else the next name
    /// unless something was found. `false`: the job is over.
    pub fn advance(&mut self, nxdomain: bool) -> bool {
        self.deadline = 0;
        (self.server, self.round) = (0, 0);
        self.kind += 1;
        if nxdomain || self.kind >= self.types.len() {
            if !self.found.is_empty() {
                return false;
            }
            self.kind = 0;
            self.name += 1;
        }
        self.name < self.names.len()
    }

    /// No answer from the current server in time: the next one, then another round.
    /// `false`: every server was asked `ROUNDS` times.
    pub fn next_server(&mut self, servers: usize) -> bool {
        self.deadline = 0;
        self.server += 1;
        if self.server >= servers.max(1) {
            self.server = 0;
            self.round += 1;
        }
        self.round < ROUNDS
    }
}

/// How long to keep an answer with this TTL (µs).
pub fn keep_us(ttl: u32) -> u64 {
    ttl.clamp(MIN_TTL, MAX_TTL) as u64 * 1_000_000
}

pub fn negative_us() -> u64 {
    NEGATIVE_US
}
