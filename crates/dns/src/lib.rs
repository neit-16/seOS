//! DNS messages (RFC 1035, 3596; mDNS RFC 6762): queries and answers in wire format, for
//! `net`'s resolver and mDNS responder and `dig`. No I/O here: host
//! tested.
#![no_std]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;

pub const A: u16 = 1;
pub const NS: u16 = 2;
pub const CNAME: u16 = 5;
pub const SOA: u16 = 6;
pub const PTR: u16 = 12;
pub const MX: u16 = 15;
pub const TXT: u16 = 16;
pub const AAAA: u16 = 28;
pub const SRV: u16 = 33;
pub const ANY: u16 = 255;
pub const CLASS_IN: u16 = 1;
/// mDNS: in a question, "answer me by unicast"; in an answer, "this replaces what you had".
pub const MDNS_BIT: u16 = 0x8000;

pub const NOERROR: u8 = 0;
pub const NXDOMAIN: u8 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The message ends too early or a field is out of range.
    Truncated,
    /// A name is longer than 255 bytes, a label longer than 63, or compression loops.
    BadName,
}

/// A record's data, decoded for the types programs use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Data {
    A([u8; 4]),
    Aaaa([u8; 16]),
    /// CNAME, NS, PTR.
    Name(String),
    Mx(u16, String),
    Txt(Vec<Vec<u8>>),
    Srv {
        priority: u16,
        weight: u16,
        port: u16,
        target: String,
    },
    Soa {
        mname: String,
        rname: String,
        serial: u32,
        minimum: u32,
    },
    Other(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub name: String,
    pub rtype: u16,
    pub class: u16,
    pub ttl: u32,
    pub data: Data,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub name: String,
    pub qtype: u16,
    pub class: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub id: u16,
    pub response: bool,
    pub truncated: bool,
    pub rcode: u8,
    pub questions: Vec<Question>,
    pub answers: Vec<Record>,
    pub authority: Vec<Record>,
    pub additional: Vec<Record>,
}

fn push_name(out: &mut Vec<u8>, name: &str) -> Result<(), Error> {
    let name = name.trim_end_matches('.');
    if name.len() > 253 {
        return Err(Error::BadName);
    }
    if !name.is_empty() {
        for label in name.split('.') {
            if label.is_empty() || label.len() > 63 {
                return Err(Error::BadName);
            }
            out.push(label.len() as u8);
            out.extend_from_slice(label.as_bytes());
        }
    }
    out.push(0);
    Ok(())
}

fn header(out: &mut Vec<u8>, id: u16, flags: u16, counts: [u16; 4]) {
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&flags.to_be_bytes());
    for c in counts {
        out.extend_from_slice(&c.to_be_bytes());
    }
}

/// A query for `name`'s `qtype` records; `recursive`: ask the server to recurse (unicast DNS;
/// false for mDNS). `class` is `CLASS_IN`, with `MDNS_BIT` for an mDNS unicast-response query.
pub fn query(
    id: u16,
    name: &str,
    qtype: u16,
    class: u16,
    recursive: bool,
) -> Result<Vec<u8>, Error> {
    let mut out = Vec::with_capacity(32 + name.len());
    header(
        &mut out,
        id,
        if recursive { 0x0100 } else { 0 },
        [1, 0, 0, 0],
    );
    push_name(&mut out, name)?;
    out.extend_from_slice(&qtype.to_be_bytes());
    out.extend_from_slice(&class.to_be_bytes());
    Ok(out)
}

/// An authoritative answer (mDNS responder): `answers` are A or AAAA records.
pub fn answer(id: u16, answers: &[Record]) -> Result<Vec<u8>, Error> {
    let mut out = Vec::new();
    header(&mut out, id, 0x8400, [0, answers.len() as u16, 0, 0]);
    for r in answers {
        push_name(&mut out, &r.name)?;
        out.extend_from_slice(&r.rtype.to_be_bytes());
        out.extend_from_slice(&r.class.to_be_bytes());
        out.extend_from_slice(&r.ttl.to_be_bytes());
        let data: &[u8] = match &r.data {
            Data::A(a) => a,
            Data::Aaaa(a) => a,
            Data::Other(d) => d,
            _ => return Err(Error::BadName),
        };
        out.extend_from_slice(&(data.len() as u16).to_be_bytes());
        out.extend_from_slice(data);
    }
    Ok(out)
}

struct Reader<'a> {
    msg: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn u8(&mut self) -> Result<u8, Error> {
        let b = *self.msg.get(self.at).ok_or(Error::Truncated)?;
        self.at += 1;
        Ok(b)
    }

    fn u16(&mut self) -> Result<u16, Error> {
        Ok(u16::from_be_bytes([self.u8()?, self.u8()?]))
    }

    fn u32(&mut self) -> Result<u32, Error> {
        Ok((self.u16()? as u32) << 16 | self.u16()? as u32)
    }

    fn bytes(&mut self, n: usize) -> Result<&[u8], Error> {
        let b = self.msg.get(self.at..self.at + n).ok_or(Error::Truncated)?;
        self.at += n;
        Ok(b)
    }

    /// A name, following compression pointers (at most 32 of them).
    fn name(&mut self) -> Result<String, Error> {
        let mut out = String::new();
        let mut at = self.at;
        let mut jumped = false;
        for _ in 0..128 {
            let len = *self.msg.get(at).ok_or(Error::Truncated)? as usize;
            match len & 0xc0 {
                0xc0 => {
                    let low = *self.msg.get(at + 1).ok_or(Error::Truncated)? as usize;
                    if !jumped {
                        self.at = at + 2;
                        jumped = true;
                    }
                    at = (len & 0x3f) << 8 | low;
                }
                0 if len == 0 => {
                    if !jumped {
                        self.at = at + 1;
                    }
                    return Ok(out);
                }
                0 => {
                    let label = self.msg.get(at + 1..at + 1 + len).ok_or(Error::Truncated)?;
                    if !out.is_empty() {
                        out.push('.');
                    }
                    out.extend(
                        label
                            .iter()
                            .map(|&b| if b.is_ascii_graphic() { b as char } else { '?' }),
                    );
                    if out.len() > 255 {
                        return Err(Error::BadName);
                    }
                    at += 1 + len;
                }
                _ => return Err(Error::BadName),
            }
        }
        Err(Error::BadName)
    }

    fn record(&mut self) -> Result<Record, Error> {
        let name = self.name()?;
        let (rtype, class, ttl) = (self.u16()?, self.u16()?, self.u32()?);
        let len = self.u16()? as usize;
        let end = self.at + len;
        if end > self.msg.len() {
            return Err(Error::Truncated);
        }
        let data = match (rtype, len) {
            (A, 4) => Data::A(self.bytes(4)?.try_into().unwrap()),
            (AAAA, 16) => Data::Aaaa(self.bytes(16)?.try_into().unwrap()),
            (CNAME | NS | PTR, _) => Data::Name(self.name()?),
            (MX, _) => Data::Mx(self.u16()?, self.name()?),
            (SRV, _) => Data::Srv {
                priority: self.u16()?,
                weight: self.u16()?,
                port: self.u16()?,
                target: self.name()?,
            },
            (SOA, _) => {
                let (mname, rname) = (self.name()?, self.name()?);
                let serial = self.u32()?;
                self.bytes(12)?; // refresh, retry, expire
                Data::Soa {
                    mname,
                    rname,
                    serial,
                    minimum: self.u32()?,
                }
            }
            (TXT, _) => {
                let mut parts = Vec::new();
                while self.at < end {
                    let n = self.u8()? as usize;
                    parts.push(self.bytes(n)?.to_vec());
                }
                Data::Txt(parts)
            }
            _ => Data::Other(self.bytes(len)?.to_vec()),
        };
        if self.at > end {
            return Err(Error::Truncated);
        }
        self.at = end;
        Ok(Record {
            name,
            rtype,
            class,
            ttl,
            data,
        })
    }
}

/// Decodes a message (query or answer).
pub fn parse(msg: &[u8]) -> Result<Message, Error> {
    let mut r = Reader { msg, at: 0 };
    let id = r.u16()?;
    let flags = r.u16()?;
    let counts = [r.u16()?, r.u16()?, r.u16()?, r.u16()?];
    let mut questions = Vec::new();
    for _ in 0..counts[0] {
        questions.push(Question {
            name: r.name()?,
            qtype: r.u16()?,
            class: r.u16()?,
        });
    }
    let mut section =
        |n: u16| -> Result<Vec<Record>, Error> { (0..n).map(|_| r.record()).collect() };
    let answers = section(counts[1])?;
    let authority = section(counts[2])?;
    let additional = section(counts[3])?;
    Ok(Message {
        id,
        response: flags & 0x8000 != 0,
        truncated: flags & 0x0200 != 0,
        rcode: (flags & 0xf) as u8,
        questions,
        answers,
        authority,
        additional,
    })
}

/// The addresses an answer gives for `name`, following its CNAMEs, and the smallest TTL among
/// the records used.
pub fn addresses(msg: &Message, name: &str) -> (Vec<Data>, u32) {
    let mut want = String::from(name.trim_end_matches('.'));
    let mut ttl = u32::MAX;
    let mut out = Vec::new();
    for _ in 0..8 {
        let mut next = None;
        for r in &msg.answers {
            if !r.name.eq_ignore_ascii_case(&want) {
                continue;
            }
            match &r.data {
                Data::A(_) | Data::Aaaa(_) => {
                    ttl = ttl.min(r.ttl);
                    out.push(r.data.clone());
                }
                Data::Name(target) if r.rtype == CNAME => {
                    ttl = ttl.min(r.ttl);
                    next = Some(target.clone());
                }
                _ => {}
            }
        }
        match next {
            Some(n) if out.is_empty() => want = n,
            _ => break,
        }
    }
    (out, if ttl == u32::MAX { 0 } else { ttl })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    /// A real answer for example.com A, with compression (dig +noedns, hand-written bytes).
    fn answer_with_cname() -> Vec<u8> {
        let mut m = Vec::new();
        header(&mut m, 0x1234, 0x8180, [1, 2, 0, 0]);
        push_name(&mut m, "www.example.com").unwrap();
        m.extend_from_slice(&[0, 1, 0, 1]);
        // www.example.com CNAME example.com (pointer to offset 16: "example.com" inside)
        m.extend_from_slice(&[0xc0, 12, 0, 5, 0, 1, 0, 0, 1, 0, 0, 2, 0xc0, 16]);
        // example.com A 93.184.215.14, ttl 60
        m.extend_from_slice(&[0xc0, 16, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 93, 184, 215, 14]);
        m
    }

    #[test]
    fn query_round_trip() {
        let q = query(7, "example.com", AAAA, CLASS_IN, true).unwrap();
        let m = parse(&q).unwrap();
        assert_eq!(m.id, 7);
        assert!(!m.response);
        assert_eq!(m.questions[0].name, "example.com");
        assert_eq!(m.questions[0].qtype, AAAA);
    }

    #[test]
    fn follows_cname_and_compression() {
        let m = parse(&answer_with_cname()).unwrap();
        assert!(m.response);
        assert_eq!(m.answers[0].data, Data::Name("example.com".into()));
        let (addrs, ttl) = addresses(&m, "www.example.com");
        assert_eq!(addrs, vec![Data::A([93, 184, 215, 14])]);
        assert_eq!(ttl, 60);
    }

    #[test]
    fn rejects_bad_messages() {
        // A compression loop: a name pointing at itself.
        let mut m = Vec::new();
        header(&mut m, 1, 0x8180, [1, 0, 0, 0]);
        m.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1]);
        assert_eq!(parse(&m), Err(Error::BadName));
        assert_eq!(parse(&[0, 1, 2]), Err(Error::Truncated));
        assert_eq!(
            query(1, &"a".repeat(64), A, CLASS_IN, true),
            Err(Error::BadName)
        );
        // Random bytes never panic.
        let mut x: u32 = 1;
        for _ in 0..2000 {
            let mut b = vec![0u8; (x % 64) as usize];
            for v in b.iter_mut() {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                *v = x as u8;
            }
            let _ = parse(&b);
        }
    }

    #[test]
    fn mdns_answer() {
        let r = Record {
            name: "seos.local".into(),
            rtype: A,
            class: CLASS_IN | MDNS_BIT,
            ttl: 120,
            data: Data::A([10, 0, 2, 15]),
        };
        let m = parse(&answer(0, &[r.clone()]).unwrap()).unwrap();
        assert_eq!(m.answers, vec![r]);
    }
}
