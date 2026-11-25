//! The network card as a smoltcp `Device`. ADR-35: the card's driver
//! is a process of its own (`nic`); frames go through the card's shared region, two rings of
//! `abi::nic::SLOTS` frames.
//!
//! Several cards: one IP stack, one link per card (`Link`, eth0, eth1...). The
//! stack has a single MAC address (eth0's) and every card's IPv4 address; a frame goes out on
//! the card whose address is its source (ARP: the sender's), its MAC rewritten to that card's,
//! and comes in with ours. smoltcp picks the source address in the destination's network, so
//! the route follows. smoltcp gives DHCP answers to the first DHCP socket only, so eth1... ask
//! through small interfaces of their own (`LinkDevice`: DHCP's answers on that card, frames
//! out on it). IPv6 stays on eth0.
//!
//! Loopback: the interface also holds 127.0.0.1/8. Frames to our own MAC address,
//! and ARP requests for our own addresses, never reach the card: they come back as received
//! frames. So 127.0.0.1 and our own address reach this machine, with all of TCP's behaviour.

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

use core::sync::atomic::Ordering::{Acquire, Relaxed, Release};

use abi::nic::{RX, SLOT, SLOTS, TX};
use libos::sel4::{seL4_IPCBuffer, seL4_Word};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::time::Instant;

/// A card's shared region in `net` (`abi::nic`): its page and its rings.
pub struct Port {
    pub index: usize,
}

impl Port {
    fn base(&self) -> usize {
        abi::nic::PORTS + self.index * abi::nic::STRIDE
    }

    pub fn page(&self) -> &'static abi::NicPage {
        // SAFETY: init maps card `index`'s region at its place in PORTS before starting net;
        // its first page is a NicPage of atomics.
        unsafe { &*(self.base() as *const abi::NicPage) }
    }

    /// Ring slot `i` of the ring at `off` (RX or TX).
    fn slot(&self, off: usize, i: u32) -> &'static mut [u8] {
        // SAFETY: the region is mapped (abi::nic::SIZE bytes); a slot is written by one side at a
        // time (the ring's producer until its head passes it, then the consumer until its tail).
        unsafe {
            core::slice::from_raw_parts_mut(
                (self.base() + off + (i % SLOTS) as usize * SLOT) as *mut u8,
                SLOT,
            )
        }
    }

    /// The card's MAC address; `None` until its `nic` has set it up.
    pub fn mac(&self) -> Option<[u8; 6]> {
        let p = self.page();
        (p.generation.load(Acquire) != 0).then(|| {
            let m = p.mac.load(Relaxed);
            core::array::from_fn(|i| (m >> (40 - 8 * i)) as u8)
        })
    }

    /// Rings `nic`'s doorbell: frames to send.
    fn ring(&self) {
        // SAFETY: init maps the IPC buffer there; net is single-threaded.
        let ipc = unsafe { &mut *(abi::IPC_BUFFER as *mut seL4_IPCBuffer) };
        ipc.seL4_Signal((abi::nic::CAP_FIRST + self.index) as seL4_Word);
    }
}

/// A card `net` sends and receives through (eth`k`).
pub struct Link {
    pub port: Port,
    pub mac: [u8; 6],
    /// Its IPv4 address (0: none yet).
    pub ip: Cell<u32>,
    pub rx: Cell<u64>,
    pub tx: Cell<u64>,
    /// DHCP's answers (UDP 67 to 68) that came on this card (eth1...), for its `LinkDevice`.
    dhcp_in: RefCell<VecDeque<Vec<u8>>>,
}

/// Offset of an IPv4 UDP frame's UDP header, if it is one.
fn udp_at(f: &[u8]) -> Option<usize> {
    let at = 14 + (*f.get(14)? & 15) as usize * 4;
    (f[12..14] == [0x08, 0x00] && f.get(23) == Some(&17) && f.len() >= at + 8).then_some(at)
}

/// Looped frames waiting to be received (about 190 KB at most).
const LOOPED: usize = 128;

/// A neighbour: its address (IPv4 in the first 4 bytes), whether IPv6, its MAC, when last seen
/// (µs).
pub type Neighbour = ([u8; 16], bool, [u8; 6], u64);

pub struct Nic {
    /// eth0, eth1...; eth0's MAC address is the stack's (`mac`).
    pub links: Vec<Link>,
    /// The link to take received frames from first (each gets its turn).
    next_rx: Cell<usize>,
    pub rx: Cell<u64>,
    pub tx: Cell<u64>,
    pub mac: [u8; 6],
    /// Our IPv6 addresses (`::1` included), for neighbour solicitations to loop back.
    ip6: RefCell<Vec<[u8; 16]>>,
    looped: RefCell<VecDeque<Vec<u8>>>,
    /// When our own addresses were last put in smoltcp's neighbour cache (µs; `announce`).
    announced: Cell<u64>,
    /// The IP MTU (DHCP option 26 may lower it).
    mtu: Cell<usize>,
    /// Neighbours seen in ARP and NDP (`ip neigh`).
    pub neighbours: RefCell<Vec<Neighbour>>,
    /// `capture`: frames in and out that match, as pcap records.
    pub capture: RefCell<Option<Capture>>,
    /// The packet filter.
    pub fw: RefCell<Fw>,
    /// ADR-44: the packet-filter plugin, while one is attached (`filter.rs`), and
    /// the frames in it let through, for the stack.
    pub filter: RefCell<Option<crate::filter::Filter>>,
    pub passed_in: RefCell<VecDeque<Vec<u8>>>,
    /// The client of a plugin detached (`fw plugin unload`) whose process has not ended yet: its
    /// next `FILTER_WAIT` is told `Closed` instead of attaching it again.
    pub filter_gone: Cell<Option<u64>>,
}

/// The packet filter's state: the rules, the UDP flows sent out, the rate-limited log.
#[derive(Default)]
pub struct Fw {
    pub config: firewall::Config,
    pub flows: firewall::Flows,
    pub blocked: u64,
    /// The log: lines in the current 10 s window, and lines not printed in it.
    window: u64,
    logged: u32,
    quiet: u32,
}

/// At most this many blocked packets logged each `LOG_WINDOW_US`.
const LOG_LINES: u32 = 10;
const LOG_WINDOW_US: u64 = 10_000_000;

impl Fw {
    /// Counts a blocked packet or call, and logs it unless 10 were logged in the last 10 s.
    pub fn note(&mut self, what: core::fmt::Arguments) {
        self.blocked += 1;
        if !self.config.log {
            return;
        }
        let now = libos::now().as_micros() as u64;
        if now >= self.window + LOG_WINDOW_US {
            if self.quiet > 0 {
                libos::eprintln!("net: fw: {} more blocked", self.quiet);
            }
            (self.window, self.logged, self.quiet) = (now, 0, 0);
        }
        if self.logged < LOG_LINES {
            self.logged += 1;
            libos::eprintln!("net: fw: blocked {what}");
        } else {
            self.quiet += 1;
        }
    }

    /// Whether an outbound call is allowed (`uid` is the caller's).
    pub fn out(
        &mut self,
        proto: firewall::Proto,
        remote: core::net::IpAddr,
        port: u16,
        uid: u32,
    ) -> bool {
        let ok = self
            .config
            .check(firewall::Dir::Out, proto, remote, port, Some(uid));
        if !ok {
            self.note(format_args!(
                "out {proto} to {remote} port {port} (uid {uid})"
            ));
        }
        ok
    }
}

/// Captured frames: pcap records (16-byte header, then the frame) in a ring of `RING` bytes;
/// the oldest whole records go when it is full.
pub struct Capture {
    pub filter: abi::CaptureFilter,
    /// The wall clock at counter 0 (µs), for the records' times.
    pub base_us: u64,
    pub ring: VecDeque<u8>,
    pub dropped: u64,
}

const RING: usize = 256 << 10;

/// A frame's protocol, source and destination address, ports.
type Fields = (u8, [u8; 16], [u8; 16], Option<(u16, u16)>);
/// Bytes of a frame kept (a full Ethernet frame).
const SNAPLEN: usize = 1514;

impl Capture {
    fn matches(&self, f: &[u8]) -> bool {
        use abi::capture::*;
        let filter = &self.filter;
        if f.len() < 14 {
            return false;
        }
        let ether = u16::from_be_bytes([f[12], f[13]]);
        // Protocol, source and destination address (16 bytes, IPv4 in the first 4), ports.
        let (proto, src, dst, ports): Fields = match ether {
            0x0806 => (ARP, [0; 16], [0; 16], None),
            0x0800 if f.len() >= 34 => {
                let ihl = (f[14] & 15) as usize * 4;
                let mut s4 = [0u8; 16];
                let mut d4 = [0u8; 16];
                s4[..4].copy_from_slice(&f[26..30]);
                d4[..4].copy_from_slice(&f[30..34]);
                let p = match f[23] {
                    6 => TCP,
                    17 => UDP,
                    1 => ICMP,
                    _ => 0,
                };
                let at = 14 + ihl;
                let ports = (matches!(p, TCP | UDP) && f.len() >= at + 4).then(|| {
                    (
                        u16::from_be_bytes([f[at], f[at + 1]]),
                        u16::from_be_bytes([f[at + 2], f[at + 3]]),
                    )
                });
                (p, s4, d4, ports)
            }
            0x86dd if f.len() >= 54 => {
                let p = match f[20] {
                    6 => TCP,
                    17 => UDP,
                    58 => ICMP,
                    _ => 0,
                };
                let ports = (matches!(p, TCP | UDP) && f.len() >= 58).then(|| {
                    (
                        u16::from_be_bytes([f[54], f[55]]),
                        u16::from_be_bytes([f[56], f[57]]),
                    )
                });
                (
                    p,
                    f[22..38].try_into().unwrap(),
                    f[38..54].try_into().unwrap(),
                    ports,
                )
            }
            _ => (0, [0; 16], [0; 16], None),
        };
        if filter.proto != 0 && filter.proto != proto {
            return false;
        }
        if filter.port != 0 && !ports.is_some_and(|(a, b)| a == filter.port || b == filter.port) {
            return false;
        }
        if filter.host.family != 0 && filter.host.addr != src && filter.host.addr != dst {
            return false;
        }
        true
    }

    fn add(&mut self, frame: &[u8]) {
        if !self.matches(frame) {
            return;
        }
        let len = frame.len().min(SNAPLEN);
        let at = self.base_us + libos::now().as_micros() as u64;
        let mut header = [0u8; 16];
        header[..4].copy_from_slice(&((at / 1_000_000) as u32).to_le_bytes());
        header[4..8].copy_from_slice(&((at % 1_000_000) as u32).to_le_bytes());
        header[8..12].copy_from_slice(&(len as u32).to_le_bytes());
        header[12..16].copy_from_slice(&(frame.len() as u32).to_le_bytes());
        while self.ring.len() + 16 + len > RING && self.ring.len() >= 16 {
            // The oldest record goes: its length is in its header.
            let old: [u8; 4] = [self.ring[8], self.ring[9], self.ring[10], self.ring[11]];
            let old = 16 + u32::from_le_bytes(old) as usize;
            self.ring.drain(..old.min(self.ring.len()));
            self.dropped += 1;
        }
        self.ring.extend(header);
        self.ring.extend(&frame[..len]);
    }

    /// Whole records from the front, as many as fit in `out`; how many bytes.
    pub fn take(&mut self, out: &mut [u8]) -> usize {
        let mut n = 0;
        while self.ring.len() >= 16 {
            let len: [u8; 4] = [self.ring[8], self.ring[9], self.ring[10], self.ring[11]];
            let size = 16 + u32::from_le_bytes(len) as usize;
            if n + size > out.len() {
                break;
            }
            for (o, b) in out[n..n + size].iter_mut().zip(self.ring.drain(..size)) {
                *o = b;
            }
            n += size;
        }
        n
    }
}

impl Nic {
    /// `links`: each card's port and MAC address, eth0 first.
    pub fn new(links: Vec<(Port, [u8; 6])>) -> Nic {
        let mac = links[0].1;
        Nic {
            links: links
                .into_iter()
                .map(|(port, mac)| Link {
                    port,
                    mac,
                    ip: Cell::new(0),
                    rx: Cell::new(0),
                    tx: Cell::new(0),
                    dhcp_in: RefCell::new(VecDeque::new()),
                })
                .collect(),
            next_rx: Cell::new(0),
            rx: Cell::new(0),
            tx: Cell::new(0),
            mac,
            ip6: RefCell::new(Vec::new()),
            looped: RefCell::new(VecDeque::new()),
            announced: Cell::new(0),
            mtu: Cell::new(1500),
            neighbours: RefCell::new(Vec::new()),
            capture: RefCell::new(None),
            fw: RefCell::new(Fw::default()),
            filter: RefCell::new(None),
            passed_in: RefCell::new(VecDeque::new()),
            filter_gone: Cell::new(None),
        }
    }

    /// A received frame the filter blocks: it opens a connection, or is a datagram no flow
    /// sent out asked for, and the rules say no. Loopback never comes this way.
    fn blocked(&self, frame: &[u8]) -> bool {
        let Some(p) = firewall::inspect(frame) else {
            return false;
        };
        if !p.opens {
            return false;
        }
        let mut fw = self.fw.borrow_mut();
        if p.proto == firewall::Proto::Udp {
            let now = libos::now().as_micros() as u64;
            // DHCP's answers, and answers to what we sent.
            if (p.sport, p.dport) == (67, 68) || fw.flows.answers(p.dport, p.src, p.sport, now) {
                return false;
            }
        }
        if fw
            .config
            .check(firewall::Dir::In, p.proto, p.src, p.dport, None)
        {
            return false;
        }
        fw.note(format_args!(
            "in {} from {} to port {}",
            p.proto, p.src, p.dport
        ));
        true
    }

    /// A frame going to the card: a UDP datagram becomes a flow its answers may use.
    fn sent(&self, frame: &[u8]) {
        if let Some(p) = firewall::inspect(frame)
            && p.proto == firewall::Proto::Udp
        {
            let now = libos::now().as_micros() as u64;
            self.fw
                .borrow_mut()
                .flows
                .sent(p.sport, p.dst, p.dport, now);
        }
    }

    /// a frame a plugin let out, to its card (as `Tx::consume` sends one). A full
    /// ring drops it, as a full card queue would; TCP sends it again.
    pub fn put_out(&self, frame: &mut [u8]) {
        let k = self.link_for(frame);
        if k > 0 {
            self.out_to_link(k, frame);
        }
        let link = &self.links[k];
        let p = link.port.page();
        if !room(p) {
            p.tx_full.store(1, Release);
            return;
        }
        let head = p.tx_head.load(Relaxed);
        let n = frame.len().min(SLOT);
        link.port.slot(TX, head)[..n].copy_from_slice(&frame[..n]);
        self.sent(frame);
        p.tx_len[(head % SLOTS) as usize].store(n as u16, Relaxed);
        p.tx_head.store(head.wrapping_add(1), Release);
        link.port.ring();
        self.tx.set(self.tx.get() + 1);
        link.tx.set(link.tx.get() + 1);
    }

    fn captured(&self, frame: &[u8]) {
        if let Some(c) = self.capture.borrow_mut().as_mut() {
            c.add(frame);
        }
    }

    /// DHCP's MTU, within 576..1500 (the card's frames are 1514 bytes at most).
    pub fn set_mtu(&self, mtu: usize) {
        self.mtu.set(mtu.clamp(576, 1500));
    }

    pub fn mtu(&self) -> usize {
        self.mtu.get()
    }

    /// eth`k`'s link status, as its `nic` last saw it.
    pub fn link_up(&self, k: usize) -> bool {
        self.links[k].port.page().link.load(Acquire) == 1
    }

    /// The link a frame from the stack goes out on: the card with its source address (ARP: the
    /// sender's); eth0 otherwise.
    fn link_for(&self, f: &[u8]) -> usize {
        if self.links.len() == 1 || f.len() < 34 {
            return 0;
        }
        let ip = match f[12..14] {
            [0x08, 0x06] => u32::from_be_bytes(f[28..32].try_into().unwrap()),
            [0x08, 0x00] => u32::from_be_bytes(f[26..30].try_into().unwrap()),
            _ => return 0,
        };
        (1..self.links.len())
            .find(|&k| ip != 0 && self.links[k].ip.get() == ip)
            .unwrap_or(0)
    }

    /// A frame leaving on eth`k` (k > 0): its source MAC addresses (Ethernet, ARP) the card's.
    fn out_to_link(&self, k: usize, f: &mut [u8]) {
        let mac = self.links[k].mac;
        f[6..12].copy_from_slice(&mac);
        if f[12..14] == [0x08, 0x06] && f.len() >= 28 && f[22..28] == self.mac {
            f[22..28].copy_from_slice(&mac);
        }
    }

    /// A frame received on eth`k` (k > 0), turned the other way; `false`: not for the stack
    /// (IPv6 stays on eth0; DHCP's answers go to the card's `LinkDevice`).
    fn in_from_link(&self, k: usize, f: &mut [u8]) -> bool {
        if f.len() < 14 || f[12..14] == [0x86, 0xdd] {
            return false;
        }
        if let Some(at) = udp_at(f)
            && f[at..at + 4] == [0, 67, 0, 68]
        {
            let mut q = self.links[k].dhcp_in.borrow_mut();
            if q.len() < 8 {
                q.push_back(f.to_vec());
            }
            return false;
        }
        let mac = self.links[k].mac;
        if f[..6] == mac {
            f[..6].copy_from_slice(&self.mac);
        }
        if f[12..14] == [0x08, 0x06] && f.len() >= 38 && f[32..38] == mac {
            f[32..38].copy_from_slice(&self.mac);
        }
        true
    }

    /// Notes the sender of an ARP packet or a neighbour advertisement (`ip neigh`).
    fn learn(&self, frame: &[u8]) {
        let entry = if frame.len() >= 42 && frame[12..14] == [0x08, 0x06] {
            // ARP: sender MAC at 22, sender IPv4 at 28.
            let mut a = [0u8; 16];
            a[..4].copy_from_slice(&frame[28..32]);
            Some((a, false, frame[22..28].try_into().unwrap()))
        } else if frame.len() >= 78
            && frame[12..14] == [0x86, 0xdd]
            && frame[20] == 58
            && matches!(frame[54], 135 | 136)
        {
            // NDP: the source (solicitation) or the target (advertisement), MAC from the frame.
            let at = if frame[54] == 136 { 62 } else { 22 };
            Some((
                frame[at..at + 16].try_into().unwrap(),
                true,
                frame[6..12].try_into().unwrap(),
            ))
        } else {
            None
        };
        let Some((addr, v6, mac)) = entry else { return };
        if self.links.iter().any(|l| l.mac == mac) || addr == [0; 16] {
            return;
        }
        let now = libos::now().as_micros() as u64;
        let mut n = self.neighbours.borrow_mut();
        n.retain(|e| !(e.0 == addr && e.1 == v6));
        if n.len() >= 32 {
            n.remove(0);
        }
        n.push((addr, v6, mac, now));
    }

    pub fn set_ip6(&self, own: Vec<[u8; 16]>) {
        if *self.ip6.borrow() != own {
            *self.ip6.borrow_mut() = own;
        }
    }

    /// Looped frames are waiting: the stack must run again (no interrupt will come).
    pub fn has_looped(&self) -> bool {
        !self.looped.borrow().is_empty() || !self.passed_in.borrow().is_empty()
    }

    /// This frame stays on this machine.
    fn is_local(&self, frame: &[u8]) -> bool {
        if frame.len() < 14 {
            return false;
        }
        if frame[..6] == self.mac {
            return true;
        }
        // ARP (0x0806) for one of our addresses: the target address at bytes 38..42.
        if frame[12..14] == [0x08, 0x06] && frame.len() >= 42 {
            let target = u32::from_be_bytes(frame[38..42].try_into().unwrap());
            return target >> 24 == 127
                || (target != 0 && self.links.iter().any(|l| l.ip.get() == target));
        }
        false
    }

    /// A neighbour solicitation (IPv6 NDP) for one of our addresses: the advertisement that
    /// answers it, as a received frame. smoltcp never answers one for ::1 itself (it skips
    /// the loopback address's solicited-node group), so the device does, for all of ours.
    fn advert_for(&self, frame: &[u8]) -> Option<Vec<u8>> {
        // IPv6 (0x86dd), ICMPv6 (58), type 135, the target at bytes 62..78.
        if frame.len() < 78 || frame[12..14] != [0x86, 0xdd] || frame[20] != 58 || frame[54] != 135
        {
            return None;
        }
        let target: [u8; 16] = frame[62..78].try_into().unwrap();
        if !self.ip6.borrow().contains(&target) {
            return None;
        }
        let asker: [u8; 16] = frame[22..38].try_into().unwrap();
        Some(self.advert(target, asker, 0x60))
    }

    /// A neighbour advertisement from our `target` to `to` (`flags`: 0x60 solicited + override,
    /// 0x20 override only), as a frame to our own MAC address.
    fn advert(&self, target: [u8; 16], to: [u8; 16], flags: u8) -> Vec<u8> {
        let mut na = alloc::vec![0u8; 14 + 40 + 32];
        na[..6].copy_from_slice(&self.mac);
        na[6..12].copy_from_slice(&self.mac);
        na[12..14].copy_from_slice(&[0x86, 0xdd]);
        // IPv6: version 6, payload 32 bytes, ICMPv6, hop limit 255.
        na[14] = 0x60;
        na[18..20].copy_from_slice(&32u16.to_be_bytes());
        na[20] = 58;
        na[21] = 255;
        na[22..38].copy_from_slice(&target);
        na[38..54].copy_from_slice(&to);
        // ICMPv6 136: the flags, the target, its link-layer address (option 2).
        let icmp = 54;
        na[icmp] = 136;
        na[icmp + 4] = flags;
        na[icmp + 8..icmp + 24].copy_from_slice(&target);
        na[icmp + 24] = 2;
        na[icmp + 25] = 1;
        na[icmp + 26..icmp + 32].copy_from_slice(&self.mac);
        // The checksum over the pseudo-header (addresses, length, next header) and the message.
        let mut sum: u32 = 32 + 58;
        for pair in na[22..54].chunks(2).chain(na[icmp..].chunks(2)) {
            sum += u16::from_be_bytes([pair[0], pair[1]]) as u32;
        }
        while sum > 0xffff {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        na[icmp + 2..icmp + 4].copy_from_slice(&(!(sum as u16)).to_be_bytes());
        na
    }

    /// While frames go out, at most every 20 s: gratuitous ARP and neighbour advertisements for
    /// our own addresses, received at once, so they stay in smoltcp's neighbour cache. Its
    /// discovery is limited to one address a second for the whole cache, which would delay
    /// the first packet to 127.0.0.1 or ::1 by a second after any other discovery.
    fn announce(&self, looped: &mut VecDeque<Vec<u8>>) {
        let now = libos::now().as_micros() as u64;
        if self.announced.get() != 0 && now < self.announced.get() + 20_000_000 {
            return;
        }
        self.announced.set(now.max(1));
        let mut v4 = alloc::vec![0x7f00_0001u32];
        v4.extend(self.links.iter().map(|l| l.ip.get()).filter(|&ip| ip != 0));
        for a in v4 {
            // Ethernet to us; ARP request (1) from `a` at our MAC, for `a`.
            let mut f = alloc::vec![0u8; 42];
            f[..6].copy_from_slice(&self.mac);
            f[6..12].copy_from_slice(&self.mac);
            f[12..14].copy_from_slice(&[0x08, 0x06]);
            f[14..22].copy_from_slice(&[0, 1, 8, 0, 6, 4, 0, 1]);
            f[22..28].copy_from_slice(&self.mac);
            f[28..32].copy_from_slice(&a.to_be_bytes());
            f[38..42].copy_from_slice(&a.to_be_bytes());
            looped.push_back(f);
        }
        let all_nodes = [0xff, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
        for &a in self.ip6.borrow().iter() {
            looped.push_back(self.advert(a, all_nodes, 0x20));
        }
    }
}

impl Device for Nic {
    type RxToken<'a> = Rx<'a>;
    type TxToken<'a> = Tx<'a>;

    fn receive(&mut self, _now: Instant) -> Option<(Rx<'_>, Tx<'_>)> {
        if let Some(frame) = self.looped.get_mut().pop_front() {
            return Some((Rx::Looped(frame), Tx { nic: self }));
        }
        // frames the plugin let in (it saw them after the `fw` rules).
        if let Some(frame) = self.passed_in.get_mut().pop_front() {
            return Some((Rx::Looped(frame), Tx { nic: self }));
        }
        let n = self.links.len();
        for step in 0..n {
            let k = (self.next_rx.get() + step) % n;
            let link = &self.links[k];
            let p = link.port.page();
            loop {
                let tail = p.rx_tail.load(Relaxed);
                if tail == p.rx_head.load(Acquire) {
                    break;
                }
                let len = (p.rx_len[(tail % SLOTS) as usize].load(Relaxed) as usize).min(SLOT);
                let frame = &mut link.port.slot(RX, tail)[..len];
                self.rx.set(self.rx.get() + 1);
                link.rx.set(link.rx.get() + 1);
                self.captured(frame);
                if (k > 0 && !self.in_from_link(k, frame)) || {
                    self.learn(frame);
                    self.blocked(frame)
                } {
                    // Dropped, as if never received; its slot goes back to nic.
                    p.rx_tail.store(tail.wrapping_add(1), Release);
                    continue;
                }
                // a plugin decides first; the frame waits for it (copied), and its
                // slot goes back to nic.
                if self.filtering() {
                    self.filter_hold(abi::net::filter::IN, frame);
                    p.rx_tail.store(tail.wrapping_add(1), Release);
                    continue;
                }
                self.next_rx.set((k + 1) % n);
                return Some((
                    Rx::Card {
                        nic: self,
                        link: k,
                        len,
                    },
                    Tx { nic: self },
                ));
            }
        }
        None
    }

    /// Only while the send ring has room: a frame for the card is never dropped here (smoltcp
    /// keeps it until then; nic signals when it has taken some). Looped frames wait for the
    /// ring's room too (rarely short).
    fn transmit(&mut self, _now: Instant) -> Option<Tx<'_>> {
        if self.links.iter().any(|l| room(l.port.page())) {
            return Some(Tx { nic: self });
        }
        for l in &self.links {
            l.port.page().tx_full.store(1, Release);
        }
        None
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = self.mtu.get() + 14;
        caps
    }
}

/// The send ring has a free slot.
fn room(p: &abi::NicPage) -> bool {
    p.tx_head
        .load(Relaxed)
        .wrapping_sub(p.tx_tail.load(Acquire))
        < SLOTS
}

pub enum Rx<'a> {
    Card {
        nic: &'a Nic,
        link: usize,
        len: usize,
    },
    Looped(Vec<u8>),
}

impl RxToken for Rx<'_> {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        match self {
            Rx::Card { nic, link, len } => {
                let port = &nic.links[link].port;
                let p = port.page();
                let tail = p.rx_tail.load(Relaxed);
                let r = f(&port.slot(RX, tail)[..len]);
                // The slot goes back to nic.
                p.rx_tail.store(tail.wrapping_add(1), Release);
                r
            }
            Rx::Looped(frame) => f(&frame),
        }
    }
}

pub struct Tx<'a> {
    nic: &'a Nic,
}

impl TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let nic = self.nic;
        // The frame is built in eth0's next slot (most frames go there), or aside when that ring
        // is full; a token that came with a received frame does not look for room first.
        let port0 = &nic.links[0].port;
        let p0 = port0.page();
        let head0 = p0.tx_head.load(Relaxed);
        let full0 = !room(p0);
        let mut aside = Vec::new();
        let frame: &mut [u8] = if full0 {
            aside.resize(len, 0);
            &mut aside
        } else {
            &mut port0.slot(TX, head0)[..len.min(SLOT)]
        };
        let r = f(frame);
        nic.announce(&mut nic.looped.borrow_mut());
        if let Some(advert) = nic.advert_for(frame) {
            nic.captured(frame);
            let mut looped = nic.looped.borrow_mut();
            if looped.len() < LOOPED {
                looped.push_back(advert);
            }
            return r;
        }
        if nic.is_local(frame) {
            nic.captured(frame);
            let mut looped = nic.looped.borrow_mut();
            if looped.len() < LOOPED {
                looped.push_back(frame.to_vec());
            }
            return r;
        }
        // a plugin decides first; the frame waits for it (copied: `put_out` sends it).
        if nic.filtering() {
            nic.captured(frame);
            nic.filter_hold(abi::net::filter::OUT, frame);
            return r;
        }
        let k = nic.link_for(frame);
        if k > 0 {
            nic.out_to_link(k, frame);
        }
        nic.captured(frame);
        let link = &nic.links[k];
        let p = link.port.page();
        if !room(p) {
            // Dropped, as a full card queue would; TCP sends it again.
            p.tx_full.store(1, Release);
            return r;
        }
        let head = p.tx_head.load(Relaxed);
        if k > 0 || full0 {
            link.port.slot(TX, head)[..frame.len()].copy_from_slice(frame);
        }
        nic.sent(frame);
        p.tx_len[(head % SLOTS) as usize].store(frame.len() as u16, Relaxed);
        p.tx_head.store(head.wrapping_add(1), Release);
        link.port.ring();
        nic.tx.set(nic.tx.get() + 1);
        link.tx.set(link.tx.get() + 1);
        r
    }
}

/// eth`k`'s own small interface for its DHCP (k > 0): DHCP's answers that came on that card in,
/// its frames straight out on the card (its own MAC address, port 68).
pub struct LinkDevice<'a> {
    pub nic: &'a Nic,
    pub k: usize,
}

pub struct LinkTx<'a> {
    nic: &'a Nic,
    k: usize,
}

pub struct LinkRx(Vec<u8>);

impl RxToken for LinkRx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(&self.0)
    }
}

impl TxToken for LinkTx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let link = &self.nic.links[self.k];
        let p = link.port.page();
        let head = p.tx_head.load(Relaxed);
        let frame = &mut link.port.slot(TX, head)[..len.min(SLOT)];
        let r = f(frame);
        self.nic.captured(frame);
        p.tx_len[(head % SLOTS) as usize].store(frame.len() as u16, Relaxed);
        p.tx_head.store(head.wrapping_add(1), Release);
        link.port.ring();
        link.tx.set(link.tx.get() + 1);
        r
    }
}

impl Device for LinkDevice<'_> {
    type RxToken<'a>
        = LinkRx
    where
        Self: 'a;
    type TxToken<'a>
        = LinkTx<'a>
    where
        Self: 'a;

    fn receive(&mut self, _now: Instant) -> Option<(LinkRx, LinkTx<'_>)> {
        if !room(self.nic.links[self.k].port.page()) {
            return None;
        }
        let frame = self.nic.links[self.k].dhcp_in.borrow_mut().pop_front()?;
        Some((
            LinkRx(frame),
            LinkTx {
                nic: self.nic,
                k: self.k,
            },
        ))
    }

    fn transmit(&mut self, _now: Instant) -> Option<LinkTx<'_>> {
        room(self.nic.links[self.k].port.page()).then_some(LinkTx {
            nic: self.nic,
            k: self.k,
        })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = 1514;
        caps
    }
}
