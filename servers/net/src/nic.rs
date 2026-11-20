//! The virtio-net card as a smoltcp `Device`: frames go through the virtqueues of
//! `virtio-drivers`, 64 descriptors each way.
//!
//! Loopback: the interface also holds 127.0.0.1/8. Frames to our own MAC address,
//! and ARP requests for our own addresses, never reach the card: they come back as received
//! frames. So 127.0.0.1 and our own address reach this machine, with all of TCP's behaviour.

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::time::Instant;
use virtio_net::Hal;
use virtio_net::virtio_drivers::device::net::VirtIONetRaw;
use virtio_net::virtio_drivers::transport::InterruptStatus;
use virtio_net::virtio_drivers::{Error as VirtioError, Result as VirtioResult};

pub const QUEUE: usize = 64;
/// Receive buffer: a full Ethernet frame plus the virtio header, one bounce slot.
pub const BUF_LEN: usize = virtio_net::SLOT;
/// Looped frames waiting to be received (about 190 KB at most).
const LOOPED: usize = 128;

/// The card: `virtio-drivers`' raw driver, with frames sent without waiting. /// `VirtIONet::send` waited for the device to finish each frame (about 45 µs on QEMU), so a
/// 6 KB socket write cost 220 µs and SFTP downloads stayed at 18 MB/s. A sent frame's buffer
/// is kept until the device gives it back; the bounce slots (`virtio_net::Hal`) hold the bytes.
pub struct Card {
    raw: VirtIONetRaw<Hal, virtio_net::Transport, QUEUE>,
    /// Receive buffers the device holds, by descriptor token.
    rx: [Option<Vec<u8>>; QUEUE],
    /// Frames being sent, by descriptor token.
    tx: [Option<Vec<u8>>; QUEUE],
}

/// A frame and where its packet is in it (after the virtio header).
pub struct Frame {
    buf: Vec<u8>,
    start: usize,
    len: usize,
}

impl Frame {
    pub fn packet(&self) -> &[u8] {
        &self.buf[self.start..self.start + self.len]
    }

    pub fn packet_mut(&mut self) -> &mut [u8] {
        &mut self.buf[self.start..self.start + self.len]
    }
}

impl Card {
    pub fn new(transport: virtio_net::Transport, buf_len: usize) -> VirtioResult<Card> {
        let mut card = Card {
            raw: VirtIONetRaw::new(transport)?,
            rx: [const { None }; QUEUE],
            tx: [const { None }; QUEUE],
        };
        for _ in 0..QUEUE {
            card.post(alloc::vec![0; buf_len])?;
        }
        Ok(card)
    }

    fn post(&mut self, mut buf: Vec<u8>) -> VirtioResult {
        // SAFETY: the buffer is kept in `rx` and not touched until `receive_complete`.
        let token = unsafe { self.raw.receive_begin(&mut buf)? };
        self.rx[token as usize] = Some(buf);
        Ok(())
    }

    pub fn ack_interrupt(&mut self) -> InterruptStatus {
        self.raw.ack_interrupt()
    }

    pub fn enable_interrupts(&mut self) {
        self.raw.enable_interrupts()
    }

    pub fn mac_address(&self) -> [u8; 6] {
        self.raw.mac_address()
    }

    pub fn receive(&mut self) -> VirtioResult<Frame> {
        let token = self.raw.poll_receive().ok_or(VirtioError::NotReady)?;
        let mut buf = self.rx[token as usize]
            .take()
            .ok_or(VirtioError::WrongToken)?;
        // SAFETY: the same buffer `receive_begin` got for this token.
        let (start, len) = unsafe { self.raw.receive_complete(token, &mut buf)? };
        Ok(Frame { buf, start, len })
    }

    pub fn recycle_rx_buffer(&mut self, frame: Frame) -> VirtioResult {
        self.post(frame.buf)
    }

    /// Takes back the buffers of frames the device has sent.
    fn reclaim(&mut self) {
        while let Some(token) = self.raw.poll_transmit() {
            let Some(buf) = self.tx[token as usize].take() else {
                break;
            };
            // SAFETY: the same buffer `transmit_begin` got for this token.
            let _ = unsafe { self.raw.transmit_complete(token, &buf) };
        }
    }

    /// Whether a frame can be sent. With the queue full, waits for the device to send one: the
    /// stack runs again only on the next request or interrupt.
    pub fn can_send(&mut self) -> bool {
        self.reclaim();
        if !self.raw.can_send() && self.tx.iter().any(Option::is_some) {
            while self.raw.poll_transmit().is_none() {
                core::hint::spin_loop();
            }
            self.reclaim();
        }
        self.raw.can_send()
    }

    pub fn new_tx_buffer(&self, len: usize) -> Frame {
        // The header is 12 bytes (10 for legacy cards); `fill_buffer_header` says which.
        let mut buf = alloc::vec![0; len + 12];
        let start = self.raw.fill_buffer_header(&mut buf).unwrap_or(12);
        buf.truncate(start + len);
        Frame { buf, start, len }
    }

    pub fn send(&mut self, frame: Frame) -> VirtioResult {
        self.reclaim();
        // SAFETY: the buffer is kept in `tx` and not touched until `transmit_complete`.
        let token = unsafe { self.raw.transmit_begin(&frame.buf)? };
        self.tx[token as usize] = Some(frame.buf);
        Ok(())
    }
}

/// A neighbour: its address (IPv4 in the first 4 bytes), whether IPv6, its MAC, when last seen
/// (µs).
pub type Neighbour = ([u8; 16], bool, [u8; 6], u64);

pub struct Nic {
    pub card: RefCell<Card>,
    pub rx: Cell<u64>,
    pub tx: Cell<u64>,
    pub mac: [u8; 6],
    /// Our IPv4 address (0: none yet), besides 127.0.0.0/8.
    pub ip: Cell<u32>,
    /// Our IPv6 addresses (`::1` included), for neighbour solicitations to loop back.
    ip6: RefCell<Vec<[u8; 16]>>,
    looped: RefCell<VecDeque<Vec<u8>>>,
    /// When our own addresses were last put in smoltcp's neighbour cache (µs; `announce`).
    announced: Cell<u64>,
    /// The IP MTU (DHCP option 26 may lower it).
    mtu: Cell<usize>,
    /// The card's device configuration (virtio-net: MAC, then the link status at +6), if found.
    pub device_cfg: usize,
    /// Neighbours seen in ARP and NDP (`ip neigh`).
    pub neighbours: RefCell<Vec<Neighbour>>,
    /// `capture`: frames in and out that match, as pcap records.
    pub capture: RefCell<Option<Capture>>,
    /// The packet filter.
    pub fw: RefCell<Fw>,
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
    pub fn new(card: Card, mac: [u8; 6]) -> Nic {
        Nic {
            card: RefCell::new(card),
            rx: Cell::new(0),
            tx: Cell::new(0),
            mac,
            ip: Cell::new(0),
            ip6: RefCell::new(Vec::new()),
            looped: RefCell::new(VecDeque::new()),
            announced: Cell::new(0),
            mtu: Cell::new(1500),
            device_cfg: 0,
            neighbours: RefCell::new(Vec::new()),
            capture: RefCell::new(None),
            fw: RefCell::new(Fw::default()),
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

    /// The link status from the card's configuration (virtio-net `STATUS` bit 0); `None`
    /// without it.
    pub fn link_up(&self) -> Option<bool> {
        if self.device_cfg == 0 {
            return None;
        }
        // SAFETY: the device configuration is mapped there (device memory); offset 6 is the
        // 16-bit status register.
        let status = unsafe { core::ptr::read_volatile((self.device_cfg + 6) as *const u16) };
        Some(status & 1 != 0)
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
        if mac == self.mac || addr == [0; 16] {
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
        !self.looped.borrow().is_empty()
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
            return target >> 24 == 127 || (target != 0 && target == self.ip.get());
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
        if self.ip.get() != 0 {
            v4.push(self.ip.get());
        }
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
        loop {
            let buf = self.card.get_mut().receive().ok()?;
            self.rx.set(self.rx.get() + 1);
            self.learn(buf.packet());
            self.captured(buf.packet());
            if self.blocked(buf.packet()) {
                // Dropped, as if never received; its buffer goes back to the card.
                let _ = self.card.get_mut().recycle_rx_buffer(buf);
                continue;
            }
            return Some((Rx::Card { nic: self, buf }, Tx { nic: self }));
        }
    }

    /// Only while the card has room: a frame for the card is never dropped here (smoltcp
    /// keeps it until then). Looped frames wait for the card's room too (rarely short).
    fn transmit(&mut self, _now: Instant) -> Option<Tx<'_>> {
        self.card.get_mut().can_send().then_some(Tx { nic: self })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = self.mtu.get() + 14;
        caps
    }
}

pub enum Rx<'a> {
    Card { nic: &'a Nic, buf: Frame },
    Looped(Vec<u8>),
}

impl RxToken for Rx<'_> {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        match self {
            Rx::Card { nic, buf } => {
                let r = f(buf.packet());
                // The buffer goes back to the device's receive queue.
                let _ = nic.card.borrow_mut().recycle_rx_buffer(buf);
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
        let mut card = self.nic.card.borrow_mut();
        let mut buf = card.new_tx_buffer(len);
        let r = f(buf.packet_mut());
        self.nic.captured(buf.packet());
        self.nic.announce(&mut self.nic.looped.borrow_mut());
        if let Some(advert) = self.nic.advert_for(buf.packet()) {
            let mut looped = self.nic.looped.borrow_mut();
            if looped.len() < LOOPED {
                looped.push_back(advert);
            }
        } else if self.nic.is_local(buf.packet()) {
            let mut looped = self.nic.looped.borrow_mut();
            if looped.len() < LOOPED {
                looped.push_back(buf.packet().to_vec());
            }
        } else {
            self.nic.sent(buf.packet());
            if card.send(buf).is_ok() {
                self.nic.tx.set(self.nic.tx.get() + 1);
            }
        }
        r
    }
}
