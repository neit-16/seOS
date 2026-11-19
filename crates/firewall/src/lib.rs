//! The packet filter's rules: `/etc/firewall` parsed, packets matched, and
//! the UDP flows sent out (so their answers come back in). No I/O here: host tested; `net`
//! applies it, inbound rules to each new connection's first packet, outbound rules to each
//! socket call (the caller's uid known there).
//!
//! ```text
//! in = deny                 # what a new inbound connection gets when no rule matches
//! out = allow
//! log = on                  # blocked packets in the system log, at most 10 lines in 10 s
//! allow = in tcp port 80
//! allow = in udp port 5353
//! allow = in icmp           # echo requests (ICMP errors and NDP always pass)
//! allow = in tcp port 22 from 10.0.2.0/24
//! deny = out tcp port 25 uid 1001
//! ```
//!
//! The first matching rule decides.
#![no_std]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dir {
    In,
    Out,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proto {
    Any,
    Tcp,
    Udp,
    Icmp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub allow: bool,
    pub dir: Dir,
    pub proto: Proto,
    /// In: our port; out: the remote port.
    pub port: Option<u16>,
    /// The remote address or network (`from` in, `to` out).
    pub net: Option<(IpAddr, u8)>,
    /// Out only: the caller's user.
    pub uid: Option<u32>,
    pub hits: u64,
}

impl fmt::Display for Proto {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Proto::Any => "any",
            Proto::Tcp => "tcp",
            Proto::Udp => "udp",
            Proto::Icmp => "icmp",
        })
    }
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let proto = self.proto;
        let (dir, side) = match self.dir {
            Dir::In => ("in", "from"),
            Dir::Out => ("out", "to"),
        };
        write!(
            f,
            "{} = {dir} {proto}",
            if self.allow { "allow" } else { "deny" }
        )?;
        if let Some(p) = self.port {
            write!(f, " port {p}")?;
        }
        if let Some((a, prefix)) = self.net {
            let full = if a.is_ipv4() { 32 } else { 128 };
            if prefix == full {
                write!(f, " {side} {a}")?;
            } else {
                write!(f, " {side} {a}/{prefix}")?;
            }
        }
        if let Some(u) = self.uid {
            write!(f, " uid {u}")?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub rules: Vec<Rule>,
    /// What a packet no rule matches gets, each way.
    pub allow_in: bool,
    pub allow_out: bool,
    pub log: bool,
}

impl Default for Config {
    /// No `/etc/firewall`: new inbound connections blocked, everything out allowed.
    fn default() -> Config {
        Config {
            rules: Vec::new(),
            allow_in: false,
            allow_out: true,
            log: true,
        }
    }
}

/// One rule's words after `allow =` or `deny =`.
pub fn parse_rule(allow: bool, words: &str) -> Result<Rule, String> {
    let mut w = words.split_whitespace();
    let dir = match w.next() {
        Some("in") => Dir::In,
        Some("out") => Dir::Out,
        _ => return Err("a rule starts with in or out".into()),
    };
    let mut rule = Rule {
        allow,
        dir,
        proto: Proto::Any,
        port: None,
        net: None,
        uid: None,
        hits: 0,
    };
    while let Some(word) = w.next() {
        match word {
            "tcp" => rule.proto = Proto::Tcp,
            "udp" => rule.proto = Proto::Udp,
            "icmp" => rule.proto = Proto::Icmp,
            "any" => rule.proto = Proto::Any,
            "port" => {
                rule.port = Some(
                    w.next()
                        .and_then(|p| p.parse().ok())
                        .filter(|&p| p != 0)
                        .ok_or("port takes a number 1-65535")?,
                )
            }
            "from" | "to" => {
                let text = w.next().ok_or("from/to takes an address")?;
                rule.net = Some(parse_net(text).ok_or_else(|| format!("bad address {text}"))?);
            }
            "uid" => {
                if dir == Dir::In {
                    return Err("uid is for out rules (packets coming in have no user)".into());
                }
                rule.uid = Some(
                    w.next()
                        .and_then(|u| u.parse().ok())
                        .ok_or("uid takes a number")?,
                );
            }
            other => return Err(format!("unknown word {other}")),
        }
    }
    if rule.port.is_some() && !matches!(rule.proto, Proto::Tcp | Proto::Udp) {
        return Err("port needs tcp or udp".into());
    }
    Ok(rule)
}

fn parse_net(text: &str) -> Option<(IpAddr, u8)> {
    let (addr, prefix) = match text.split_once('/') {
        Some((a, p)) => (a.parse::<IpAddr>().ok()?, Some(p.parse::<u8>().ok()?)),
        None => (text.parse::<IpAddr>().ok()?, None),
    };
    let full = if addr.is_ipv4() { 32 } else { 128 };
    let prefix = prefix.unwrap_or(full);
    (prefix <= full).then_some((addr, prefix))
}

/// `/etc/firewall`. `Err`: the first bad line, as `line N: why`.
pub fn parse(text: &str) -> Result<Config, String> {
    let mut c = Config::default();
    for (n, raw) in text.lines().enumerate() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let err = |why: &str| format!("line {}: {why}", n + 1);
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| err("expected key = value"))?;
        let (key, value) = (key.trim(), value.trim());
        let action = |v: &str| match v {
            "allow" => Ok(true),
            "deny" => Ok(false),
            _ => Err(err("allow or deny")),
        };
        match key {
            "in" => c.allow_in = action(value)?,
            "out" => c.allow_out = action(value)?,
            "log" => {
                c.log = match value {
                    "on" => true,
                    "off" => false,
                    _ => return Err(err("log is on or off")),
                }
            }
            "allow" | "deny" => c
                .rules
                .push(parse_rule(key == "allow", value).map_err(|e| err(&e))?),
            _ => return Err(err("unknown key")),
        }
        if c.rules.len() > 256 {
            return Err(err("at most 256 rules"));
        }
    }
    Ok(c)
}

fn in_net(a: IpAddr, (net, prefix): (IpAddr, u8)) -> bool {
    let bits = |a: IpAddr| -> (u128, u32) {
        match a {
            IpAddr::V4(v) => (u32::from(v) as u128, 32),
            // An IPv4-mapped IPv6 address is that IPv4 address.
            IpAddr::V6(v) => match v.to_ipv4_mapped() {
                Some(v4) => (u32::from(v4) as u128, 32),
                None => (u128::from(v), 128),
            },
        }
    };
    let ((a, wa), (n, wn)) = (bits(a), bits(net));
    if wa != wn {
        return false;
    }
    let shift = wn - prefix as u32;
    shift >= 128 || a >> shift == n >> shift
}

impl Config {
    /// Whether a new connection (or datagram, or echo request) is allowed: `dir` in or out,
    /// `remote` the other side, `port` ours (in) or theirs (out), `uid` the caller's (out).
    /// Counts the hit.
    pub fn check(
        &mut self,
        dir: Dir,
        proto: Proto,
        remote: IpAddr,
        port: u16,
        uid: Option<u32>,
    ) -> bool {
        for r in self.rules.iter_mut() {
            let hit = r.dir == dir
                && (r.proto == Proto::Any || r.proto == proto)
                && r.port.is_none_or(|p| p == port)
                && r.net.is_none_or(|n| in_net(remote, n))
                && r.uid.is_none_or(|u| uid == Some(u));
            if hit {
                r.hits += 1;
                return r.allow;
            }
        }
        match dir {
            Dir::In => self.allow_in,
            Dir::Out => self.allow_out,
        }
    }
}

/// What the filter needs of a received frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Packet {
    pub proto: Proto,
    pub src: IpAddr,
    pub dst: IpAddr,
    pub sport: u16,
    pub dport: u16,
    /// It opens something: a TCP SYN without ACK, an ICMP echo request; UDP always (the
    /// caller checks its flows).
    pub opens: bool,
}

/// An Ethernet frame's IP packet, if the filter has a say: `None` for ARP, NDP, ICMP errors,
/// later fragments and anything unknown (they pass).
pub fn inspect(f: &[u8]) -> Option<Packet> {
    let ethertype = u16::from_be_bytes([*f.get(12)?, *f.get(13)?]);
    let (proto, src, dst, l4) = match ethertype {
        0x0800 => {
            let ip = f.get(14..)?;
            if ip.len() < 20 {
                return None;
            }
            let ihl = (*ip.first()? & 15) as usize * 4;
            // A later fragment has no transport header: it passes (the first one decides).
            let frag = u16::from_be_bytes([*ip.get(6)?, *ip.get(7)?]) & 0x1fff;
            if frag != 0 || ihl < 20 {
                return None;
            }
            let src = Ipv4Addr::new(ip[12], ip[13], ip[14], ip[15]);
            let dst = Ipv4Addr::new(ip[16], ip[17], ip[18], ip[19]);
            (ip[9], IpAddr::V4(src), IpAddr::V4(dst), ip.get(ihl..)?)
        }
        0x86dd => {
            let ip = f.get(14..54)?;
            let src = Ipv6Addr::from(<[u8; 16]>::try_from(&ip[8..24]).ok()?);
            let dst = Ipv6Addr::from(<[u8; 16]>::try_from(&ip[24..40]).ok()?);
            // Extension headers (fragments among them) pass.
            (ip[6], IpAddr::V6(src), IpAddr::V6(dst), f.get(54..)?)
        }
        _ => return None,
    };
    let port =
        |o: usize| -> Option<u16> { Some(u16::from_be_bytes([*l4.get(o)?, *l4.get(o + 1)?])) };
    let (proto, sport, dport, opens) = match proto {
        6 => {
            let flags = *l4.get(13)?;
            // SYN without ACK.
            (Proto::Tcp, port(0)?, port(2)?, flags & 0x12 == 0x02)
        }
        17 => (Proto::Udp, port(0)?, port(2)?, true),
        // Echo requests only: errors, replies and NDP pass.
        1 if *l4.first()? == 8 => (Proto::Icmp, 0, 0, true),
        58 if *l4.first()? == 128 => (Proto::Icmp, 0, 0, true),
        _ => return None,
    };
    Some(Packet {
        proto,
        src,
        dst,
        sport,
        dport,
        opens,
    })
}

/// UDP flows sent out, so that their answers come back in: (our port, remote address, remote
/// port, last used µs).
#[derive(Default)]
pub struct Flows {
    flows: Vec<(u16, IpAddr, u16, u64)>,
}

/// A UDP flow is forgotten after this long without a datagram out (µs).
pub const FLOW_US: u64 = 120_000_000;
const FLOWS: usize = 256;

impl Flows {
    pub fn sent(&mut self, local: u16, remote: IpAddr, rport: u16, now: u64) {
        if let Some(f) = self
            .flows
            .iter_mut()
            .find(|f| f.0 == local && f.1 == remote && f.2 == rport)
        {
            f.3 = now;
            return;
        }
        self.flows.retain(|f| now.saturating_sub(f.3) < FLOW_US);
        if self.flows.len() >= FLOWS {
            // The least recently used goes.
            if let Some(i) = (0..self.flows.len()).min_by_key(|&i| self.flows[i].3) {
                self.flows.swap_remove(i);
            }
        }
        self.flows.push((local, remote, rport, now));
    }

    /// An answer to a flow: from where we sent to, to the port we sent from. Multicast and
    /// broadcast questions (mDNS, DHCP) get answers from anyone.
    pub fn answers(&self, local: u16, remote: IpAddr, rport: u16, now: u64) -> bool {
        self.flows.iter().any(|f| {
            f.0 == local
                && f.2 == rport
                && now.saturating_sub(f.3) < FLOW_US
                && (f.1 == remote || f.1.is_multicast() || f.1 == IpAddr::V4(Ipv4Addr::BROADCAST))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ETC: &str = "# test\nin = deny\nlog = off\nallow = in tcp port 80\n\
        allow = in tcp port 22 from 10.0.2.0/24\nallow = in icmp\n\
        deny = out tcp port 25 uid 1001\nallow = in udp port 5353 from fe80::/10\n";

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn parses_and_prints() {
        let c = parse(ETC).unwrap();
        assert!(!c.allow_in && c.allow_out && !c.log);
        assert_eq!(c.rules.len(), 5);
        let text: Vec<String> = c.rules.iter().map(|r| format!("{r}")).collect();
        assert_eq!(text[1], "allow = in tcp port 22 from 10.0.2.0/24");
        assert_eq!(text[3], "deny = out tcp port 25 uid 1001");
        // What is printed parses back the same.
        for r in &c.rules {
            let t = format!("{r}");
            let (k, v) = t.split_once(" = ").unwrap();
            assert_eq!(&parse_rule(k == "allow", v).unwrap(), r);
        }
        for bad in [
            "allow = sideways tcp",
            "allow = in tcp port 0",
            "allow = in icmp port 3",
            "allow = in tcp uid 3",
            "allow = in tcp from 10.0.0.0/33",
            "in = maybe",
            "frobnicate = 1",
            "allow",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert_eq!(
            parse("\n\nallow = up").unwrap_err(),
            "line 3: a rule starts with in or out"
        );
    }

    #[test]
    fn matches_first_rule() {
        let mut c = parse(ETC).unwrap();
        assert!(c.check(Dir::In, Proto::Tcp, ip("8.8.8.8"), 80, None));
        assert!(!c.check(Dir::In, Proto::Tcp, ip("8.8.8.8"), 81, None));
        assert!(c.check(Dir::In, Proto::Tcp, ip("10.0.2.2"), 22, None));
        assert!(!c.check(Dir::In, Proto::Tcp, ip("10.0.3.2"), 22, None));
        assert!(c.check(Dir::In, Proto::Icmp, ip("::2"), 0, None));
        assert!(!c.check(Dir::Out, Proto::Tcp, ip("1.2.3.4"), 25, Some(1001)));
        assert!(c.check(Dir::Out, Proto::Tcp, ip("1.2.3.4"), 25, Some(0)));
        assert!(c.check(Dir::In, Proto::Udp, ip("fe80::1"), 5353, None));
        assert!(!c.check(Dir::In, Proto::Udp, ip("10.0.2.2"), 5353, None));
        // An IPv4-mapped address matches its IPv4 network; a /0 matches everything.
        assert!(c.check(Dir::In, Proto::Tcp, ip("::ffff:10.0.2.9"), 22, None));
        assert!(in_net(ip("1.2.3.4"), (ip("0.0.0.0"), 0)));
        assert_eq!(c.rules[0].hits, 1);
    }

    fn frame(ethertype: u16, ip: &[u8]) -> Vec<u8> {
        let mut f = alloc::vec![0u8; 12];
        f.extend_from_slice(&ethertype.to_be_bytes());
        f.extend_from_slice(ip);
        f
    }

    fn v4(proto: u8, frag: u16, l4: &[u8]) -> Vec<u8> {
        let mut h = alloc::vec![0x45, 0, 0, 0, 0, 0];
        h.extend_from_slice(&frag.to_be_bytes());
        h.extend_from_slice(&[64, proto, 0, 0, 10, 0, 2, 2, 10, 0, 2, 15]);
        h.extend_from_slice(l4);
        frame(0x0800, &h)
    }

    #[test]
    fn inspects_frames() {
        let mut tcp = alloc::vec![0u8; 20];
        tcp[..4].copy_from_slice(&[0xc0, 0x00, 0x00, 0x51]); // 49152 -> 81
        tcp[13] = 0x02; // SYN
        let p = inspect(&v4(6, 0, &tcp)).unwrap();
        assert_eq!(
            (p.proto, p.src, p.dport, p.opens),
            (Proto::Tcp, ip("10.0.2.2"), 81, true)
        );
        tcp[13] = 0x12; // SYN+ACK: an answer
        assert!(!inspect(&v4(6, 0, &tcp)).unwrap().opens);
        // A later fragment, an ICMP error, ARP: nothing to say.
        assert_eq!(inspect(&v4(6, 185, &tcp)), None);
        assert_eq!(inspect(&v4(1, 0, &[3, 3, 0, 0])), None);
        assert_eq!(inspect(&frame(0x0806, &[0; 28])), None);
        assert_eq!(
            inspect(&v4(1, 0, &[8, 0, 0, 0])).unwrap().proto,
            Proto::Icmp
        );
        // IPv6: UDP to 5353; NDP (135) passes; truncated frames do not panic.
        let mut h6 = alloc::vec![0x60, 0, 0, 0, 0, 8, 17, 255];
        h6.extend_from_slice(&[0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        h6.extend_from_slice(&[0xff, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xfb]);
        let mut udp = h6.clone();
        udp.extend_from_slice(&[0x14, 0xe9, 0x14, 0xe9, 0, 8, 0, 0]);
        let p = inspect(&frame(0x86dd, &udp)).unwrap();
        assert_eq!((p.proto, p.dport, p.src), (Proto::Udp, 5353, ip("fe80::1")));
        let mut ndp = h6;
        ndp[6] = 58;
        ndp.extend_from_slice(&[135, 0, 0, 0]);
        assert_eq!(inspect(&frame(0x86dd, &ndp)), None);
        for n in 0..60 {
            let f = v4(6, 0, &tcp);
            let _ = inspect(&f[..n.min(f.len())]);
        }
    }

    #[test]
    fn flows_let_answers_in() {
        let mut f = Flows::default();
        f.sent(40000, ip("10.0.2.3"), 53, 1);
        assert!(f.answers(40000, ip("10.0.2.3"), 53, 2));
        assert!(!f.answers(40000, ip("10.0.2.4"), 53, 2));
        assert!(!f.answers(40001, ip("10.0.2.3"), 53, 2));
        assert!(!f.answers(40000, ip("10.0.2.3"), 53, 2 + FLOW_US));
        f.sent(5353, ip("224.0.0.251"), 5353, 1);
        assert!(f.answers(5353, ip("10.0.2.2"), 5353, 2));
        for p in 0..300u16 {
            f.sent(p, ip("1.1.1.1"), 53, 10 + p as u64);
        }
        assert!(f.flows.len() <= FLOWS);
    }
}
