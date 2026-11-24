//! CPU benchmarks, built twice from this one source: as the native seOS
//! command `cpubench` (apps/bench) and as the WebAssembly module `cpu.wasm` (tests/wasm), to
//! measure how much slower a module is than native code. No I/O: each kernel returns a
//! checksum, the same on every engine (a wrong one means a miscompiled kernel); callers time it.
#![no_std]

extern crate alloc;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write;

/// A kernel: its name, and the function returning its checksum.
pub type Kernel = (&'static str, fn() -> u64);

pub const KERNELS: &[Kernel] = &[
    ("sha256", sha256_64mib),
    ("json", json),
    ("lz", lz),
    ("coremark", coremark),
];

/// Runs the kernel named `only` (every kernel when empty), and passes one line per kernel to
/// `out`: `CPU <engine> <kernel> us=<µs> sum=<checksum>`. False if no kernel has that name.
pub fn run(
    engine: &str,
    only: &str,
    now_us: impl Fn() -> u64,
    mut out: impl FnMut(core::fmt::Arguments),
) -> bool {
    let mut found = false;
    for &(name, kernel) in KERNELS
        .iter()
        .filter(|(n, _)| only.is_empty() || *n == only)
    {
        found = true;
        let start = now_us();
        let sum = kernel();
        let us = now_us() - start;
        out(format_args!("CPU {engine} {name} us={us} sum={sum:016x}\n"));
    }
    found
}

/// xorshift64*: the same pseudo-random input on every engine.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
}

// ---- SHA-256 of 64 MiB ----

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// Portable SHA-256 (no CPU extensions on either engine, so both run the same algorithm).
pub struct Sha256 {
    h: [u32; 8],
    buf: [u8; 64],
    len: usize,
    total: u64,
}

impl Default for Sha256 {
    fn default() -> Self {
        Sha256 {
            h: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0; 64],
            len: 0,
            total: 0,
        }
    }
}

impl Sha256 {
    pub fn update(&mut self, mut data: &[u8]) {
        self.total += data.len() as u64;
        if self.len > 0 {
            let n = (64 - self.len).min(data.len());
            self.buf[self.len..self.len + n].copy_from_slice(&data[..n]);
            self.len += n;
            data = &data[n..];
            if self.len < 64 {
                return;
            }
            let b = self.buf;
            self.block(&b);
            self.len = 0;
        }
        let (blocks, rest) = data.as_chunks::<64>();
        for b in blocks {
            self.block(b);
        }
        self.buf[..rest.len()].copy_from_slice(rest);
        self.len = rest.len();
    }

    pub fn finish(mut self) -> [u8; 32] {
        let bits = self.total * 8;
        self.update(&[0x80]);
        while self.len != 56 {
            self.update(&[0]);
        }
        self.update(&bits.to_be_bytes());
        let mut out = [0; 32];
        for (o, h) in out.chunks_mut(4).zip(self.h) {
            o.copy_from_slice(&h.to_be_bytes());
        }
        out
    }

    fn block(&mut self, b: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(b[4 * i..4 * i + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let t2 = s0.wrapping_add((a & b) ^ (a & c) ^ (b & c));
            (h, g, f, e, d, c, b, a) = (g, f, e, d.wrapping_add(t1), c, b, a, t1.wrapping_add(t2));
        }
        for (s, v) in self.h.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *s = s.wrapping_add(v);
        }
    }
}

/// 1 MiB of pseudo-random bytes hashed 64 times as one 64 MiB stream (a module's memory is
/// 16 MiB by default).
fn sha256_64mib() -> u64 {
    let mut rng = Rng(0x5eed_0001);
    let mut buf = vec![0u8; 1 << 20];
    for c in buf.as_chunks_mut::<8>().0 {
        *c = rng.next().to_le_bytes();
    }
    let mut h = Sha256::default();
    for _ in 0..64 {
        h.update(&buf);
    }
    u64::from_be_bytes(h.finish()[..8].try_into().unwrap())
}

// ---- JSON: a 1 MB document parsed into a tree, ten times ----

#[derive(Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

/// Parses one JSON value (the whole of `text`, but for white space around it).
pub fn parse_json(text: &str) -> Option<Json> {
    let mut p = Parser {
        s: text.as_bytes(),
        at: 0,
    };
    let v = p.value()?;
    p.ws();
    (p.at == p.s.len()).then_some(v)
}

struct Parser<'a> {
    s: &'a [u8],
    at: usize,
}

impl Parser<'_> {
    fn ws(&mut self) {
        while matches!(self.s.get(self.at), Some(b' ' | b'\n' | b'\r' | b'\t')) {
            self.at += 1;
        }
    }

    fn bump(&mut self) -> Option<u8> {
        let c = *self.s.get(self.at)?;
        self.at += 1;
        Some(c)
    }

    fn eat(&mut self, c: u8) -> bool {
        let yes = self.s.get(self.at) == Some(&c);
        self.at += yes as usize;
        yes
    }

    fn digit(&mut self) -> Option<u8> {
        let d = self.s.get(self.at)?.wrapping_sub(b'0');
        (d < 10).then(|| {
            self.at += 1;
            d
        })
    }

    fn value(&mut self) -> Option<Json> {
        self.ws();
        match *self.s.get(self.at)? {
            b'{' => {
                self.at += 1;
                let mut fields = Vec::new();
                self.ws();
                if self.eat(b'}') {
                    return Some(Json::Obj(fields));
                }
                loop {
                    self.ws();
                    let k = self.string()?;
                    self.ws();
                    if !self.eat(b':') {
                        return None;
                    }
                    fields.push((k, self.value()?));
                    self.ws();
                    match self.bump()? {
                        b',' => {}
                        b'}' => return Some(Json::Obj(fields)),
                        _ => return None,
                    }
                }
            }
            b'[' => {
                self.at += 1;
                let mut items = Vec::new();
                self.ws();
                if self.eat(b']') {
                    return Some(Json::Arr(items));
                }
                loop {
                    items.push(self.value()?);
                    self.ws();
                    match self.bump()? {
                        b',' => {}
                        b']' => return Some(Json::Arr(items)),
                        _ => return None,
                    }
                }
            }
            b'"' => self.string().map(Json::Str),
            b't' => self.word("true", Json::Bool(true)),
            b'f' => self.word("false", Json::Bool(false)),
            b'n' => self.word("null", Json::Null),
            _ => self.number(),
        }
    }

    fn word(&mut self, w: &str, v: Json) -> Option<Json> {
        let end = self.at + w.len();
        (self.s.get(self.at..end)? == w.as_bytes()).then(|| {
            self.at = end;
            v
        })
    }

    fn string(&mut self) -> Option<String> {
        if !self.eat(b'"') {
            return None;
        }
        let mut out = Vec::new();
        loop {
            match self.bump()? {
                b'"' => return String::from_utf8(out).ok(),
                b'\\' => match self.bump()? {
                    b'n' => out.push(b'\n'),
                    b't' => out.push(b'\t'),
                    b'r' => out.push(b'\r'),
                    b'b' => out.push(8),
                    b'f' => out.push(12),
                    c @ (b'/' | b'\\' | b'"') => out.push(c),
                    b'u' => {
                        let hex = core::str::from_utf8(self.s.get(self.at..self.at + 4)?).ok()?;
                        self.at += 4;
                        // shortcut: a surrogate pair is refused, not joined; fine for this input.
                        let c = char::from_u32(u32::from_str_radix(hex, 16).ok()?)?;
                        out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                    }
                    _ => return None,
                },
                c if c < 0x20 => return None,
                c => out.push(c),
            }
        }
    }

    /// Not correctly rounded (no big-number arithmetic), but IEEE operations in a fixed order:
    /// the same bits on every engine.
    fn number(&mut self) -> Option<Json> {
        let neg = self.eat(b'-');
        let (mut v, mut digits) = (0f64, 0);
        while let Some(d) = self.digit() {
            v = v * 10.0 + d as f64;
            digits += 1;
        }
        if digits == 0 {
            return None;
        }
        if self.eat(b'.') {
            let mut scale = 1.0;
            while let Some(d) = self.digit() {
                scale /= 10.0;
                v += d as f64 * scale;
            }
        }
        if self.eat(b'e') || self.eat(b'E') {
            let eneg = self.eat(b'-');
            if !eneg {
                self.eat(b'+');
            }
            let mut e = 0u32;
            while let Some(d) = self.digit() {
                e = e.saturating_mul(10).saturating_add(d as u32);
            }
            let mut p = 1.0;
            for _ in 0..e.min(400) {
                p *= 10.0;
            }
            v = if eneg { v / p } else { v * p };
        }
        Some(Json::Num(if neg { -v } else { v }))
    }
}

fn json_doc(items: usize) -> String {
    let mut rng = Rng(0x5eed_0002);
    let mut s = String::from("[");
    for i in 0..items {
        let r = rng.next();
        let _ = write!(
            s,
            "{}{{\"id\":{i},\"name\":\"item-{:x}\",\"price\":{}.{:02},\"tags\":[\"t{}\",\"edge\"],\
             \"ok\":{},\"pos\":{{\"x\":{},\"y\":{}e-2}},\"note\":\"a \\\"quoted\\\" word\\n\\u00e9\",\"gone\":null}}",
            if i > 0 { "," } else { "" },
            r & 0xffff_ffff,
            r >> 48,
            (r >> 8) % 100,
            r % 7,
            r & 1 == 0,
            (r as i32 >> 8) % 1000,
            (r >> 20) % 10000,
        );
    }
    s.push(']');
    s
}

fn json_sum(j: &Json) -> u64 {
    match j {
        Json::Null => 7,
        Json::Bool(b) => 1 + *b as u64,
        Json::Num(v) => (*v * 100.0) as i64 as u64,
        Json::Str(s) => s.len() as u64 + s.bytes().next().unwrap_or(0) as u64,
        Json::Arr(items) => items.iter().fold(items.len() as u64, |a, v| {
            a.wrapping_mul(31).wrapping_add(json_sum(v))
        }),
        Json::Obj(fields) => fields.iter().fold(fields.len() as u64, |a, (k, v)| {
            a.wrapping_mul(31)
                .wrapping_add(k.len() as u64)
                .wrapping_add(json_sum(v))
        }),
    }
}

fn json() -> u64 {
    let doc = json_doc(6000);
    let mut sum = doc.len() as u64;
    for _ in 0..10 {
        sum = sum.wrapping_add(parse_json(&doc).as_ref().map_or(u64::MAX, json_sum));
    }
    sum
}

// ---- LZ: 4 MiB of text compressed and decompressed, four times ----

const MIN_MATCH: usize = 4;

/// LZ77 with a hash table of the last position of each 4-byte prefix (the LZ4 approach; not
/// LZ4's format). Sequences: a token (literal count << 4 | match length - 4, 15 meaning "more
/// bytes follow"), the literals, then a 2-byte offset; the last sequence has literals only.
pub fn compress(input: &[u8]) -> Vec<u8> {
    let mut table = vec![0u32; 1 << 16]; // position + 1
    let mut out = Vec::with_capacity(input.len() / 2);
    let (mut anchor, mut i) = (0, 0);
    while i + MIN_MATCH <= input.len() {
        let word = u32::from_le_bytes(input[i..i + 4].try_into().unwrap());
        let h = (word.wrapping_mul(2_654_435_761) >> 16) as usize;
        let cand = table[h] as usize;
        table[h] = (i + 1) as u32;
        if cand > 0 && i - (cand - 1) <= 0xffff && input[cand - 1..cand + 3] == input[i..i + 4] {
            let m = cand - 1;
            let mut len = MIN_MATCH;
            while i + len < input.len() && input[m + len] == input[i + len] {
                len += 1;
            }
            sequence(&mut out, &input[anchor..i], Some(((i - m) as u16, len)));
            i += len;
            anchor = i;
        } else {
            i += 1;
        }
    }
    sequence(&mut out, &input[anchor..], None);
    out
}

fn sequence(out: &mut Vec<u8>, lits: &[u8], m: Option<(u16, usize)>) {
    let more = |out: &mut Vec<u8>, mut n: usize| {
        while n >= 255 {
            out.push(255);
            n -= 255;
        }
        out.push(n as u8);
    };
    let ml = m.map_or(0, |(_, l)| l - MIN_MATCH);
    out.push(((lits.len().min(15) as u8) << 4) | ml.min(15) as u8);
    if lits.len() >= 15 {
        more(out, lits.len() - 15);
    }
    out.extend_from_slice(lits);
    if let Some((off, _)) = m {
        out.extend_from_slice(&off.to_le_bytes());
        if ml >= 15 {
            more(out, ml - 15);
        }
    }
}

/// The inverse of `compress`; None for input it cannot have made.
pub fn decompress(data: &[u8], size_hint: usize) -> Option<Vec<u8>> {
    let more = |p: &mut usize| -> Option<usize> {
        let mut n = 0;
        loop {
            let b = *data.get(*p)?;
            *p += 1;
            n += b as usize;
            if b != 255 {
                return Some(n);
            }
        }
    };
    let mut out = Vec::with_capacity(size_hint);
    let mut p = 0;
    loop {
        let t = *data.get(p)?;
        p += 1;
        let mut lits = (t >> 4) as usize;
        if lits == 15 {
            lits += more(&mut p)?;
        }
        out.extend_from_slice(data.get(p..p + lits)?);
        p += lits;
        if p == data.len() {
            return Some(out);
        }
        let off = u16::from_le_bytes([*data.get(p)?, *data.get(p + 1)?]) as usize;
        p += 2;
        let mut len = (t & 15) as usize;
        if len == 15 {
            len += more(&mut p)?;
        }
        if off == 0 || off > out.len() {
            return None;
        }
        let start = out.len() - off;
        for k in 0..len + MIN_MATCH {
            out.push(out[start + k]); // may overlap what it copies
        }
    }
}

fn text(len: usize) -> Vec<u8> {
    const WORDS: &[&str] = &[
        "the",
        "edge",
        "device",
        "sends",
        "a",
        "packet",
        "to",
        "seL4",
        "kernel",
        "and",
        "every",
        "module",
        "runs",
        "in",
        "its",
        "own",
        "process",
        "with",
        "memory",
        "it",
        "was",
        "given",
        "sandbox",
        "capability",
        "network",
        "file",
        "system",
        "reads",
        "writes",
        "block",
    ];
    let mut rng = Rng(0x5eed_0003);
    let mut out = Vec::with_capacity(len + 32);
    while out.len() < len {
        let r = rng.next();
        out.extend_from_slice(WORDS[(r % WORDS.len() as u64) as usize].as_bytes());
        out.push(match r >> 60 {
            0 => b'\n',
            1 => b',',
            _ => b' ',
        });
        if r >> 56 == 0x2a {
            let _ = write!(Bytes(&mut out), "{} ", r >> 40);
        }
    }
    out.truncate(len);
    out
}

struct Bytes<'a>(&'a mut Vec<u8>);

impl Write for Bytes<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        self.0.extend_from_slice(s.as_bytes());
        Ok(())
    }
}

fn fnv(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ b as u64).wrapping_mul(0x100_0000_01b3)
    })
}

/// Four rounds: one would be over in a tenth of the other kernels' time.
fn lz() -> u64 {
    let input = text(4 << 20);
    let mut sum = 0u64;
    for _ in 0..4 {
        let packed = compress(&input);
        sum = sum.wrapping_add(match decompress(&packed, input.len()) {
            Some(back) if back == input => (packed.len() as u64) << 32 ^ fnv(&back),
            _ => return u64::MAX,
        });
    }
    sum
}

// ---- CoreMark's workloads (list, matrix, state machine, CRC), ported to Rust ----

// Not EEMBC's CoreMark (C, its own run rules): the same kinds of work, so not a CoreMark score.

const ITERATIONS: u16 = 6000;

fn crc8(data: u8, mut crc: u16) -> u16 {
    let mut d = data;
    for _ in 0..8 {
        let x = (d as u16 ^ crc) & 1;
        d >>= 1;
        crc = if x == 1 {
            ((crc ^ 0x4002) >> 1) | 0x8000
        } else {
            crc >> 1
        };
    }
    crc
}

fn crc16(v: u16, crc: u16) -> u16 {
    crc8((v >> 8) as u8, crc8(v as u8, crc))
}

const NIL: u32 = u32::MAX;

#[derive(Clone, Copy)]
struct Node {
    data: i16,
    idx: i16,
    next: u32,
}

/// A linked list in an arena: find, reverse and merge sort (by data, then back by index).
fn list_iter(nodes: &mut [Node], head: &mut u32, seed: u16) -> u16 {
    let (mut found, mut missed, mut ret) = (0u16, 0u16, 0u16);
    for i in 0..8u16 {
        let key = ((i ^ seed) & 0xff) as i16;
        let mut n = *head;
        while n != NIL && nodes[n as usize].data & 0xff != key {
            n = nodes[n as usize].next;
        }
        if n == NIL {
            missed += 1;
        } else {
            found += 1;
            ret ^= nodes[n as usize].data as u16;
            *head = reverse(nodes, *head);
        }
    }
    ret = ret.wrapping_add(found.wrapping_mul(4)).wrapping_sub(missed);
    *head = sort(nodes, *head, |a, b| a.data <= b.data);
    let mut n = *head;
    while n != NIL {
        let node = &mut nodes[n as usize];
        ret = crc16(node.data as u16, ret);
        node.data = node.data.wrapping_add((seed & 0x3f) as i16).wrapping_mul(3) ^ node.idx;
        n = node.next;
    }
    *head = sort(nodes, *head, |a, b| a.idx <= b.idx);
    ret
}

fn reverse(nodes: &mut [Node], mut n: u32) -> u32 {
    let mut prev = NIL;
    while n != NIL {
        let next = nodes[n as usize].next;
        nodes[n as usize].next = prev;
        prev = n;
        n = next;
    }
    prev
}

/// Bottom-up merge sort of a linked list (as CoreMark's `core_list_mergesort`), stable.
fn sort(nodes: &mut [Node], mut head: u32, le: impl Fn(&Node, &Node) -> bool) -> u32 {
    let mut size = 1;
    loop {
        let (mut p, mut tail, mut merges) = (head, NIL, 0);
        head = NIL;
        while p != NIL {
            merges += 1;
            let mut q = p;
            let mut psize = 0;
            while psize < size && q != NIL {
                psize += 1;
                q = nodes[q as usize].next;
            }
            let mut qsize = size;
            while psize > 0 || (qsize > 0 && q != NIL) {
                let take_p = qsize == 0
                    || q == NIL
                    || (psize > 0 && le(&nodes[p as usize], &nodes[q as usize]));
                let e = if take_p {
                    let e = p;
                    p = nodes[p as usize].next;
                    psize -= 1;
                    e
                } else {
                    let e = q;
                    q = nodes[q as usize].next;
                    qsize -= 1;
                    e
                };
                if tail == NIL {
                    head = e;
                } else {
                    nodes[tail as usize].next = e;
                }
                tail = e;
            }
            p = q;
        }
        nodes[tail as usize].next = NIL;
        if merges <= 1 {
            return head;
        }
        size *= 2;
    }
}

const N: usize = 16;

/// CoreMark's `matrix_sum`: counts rises, and steps of 10 past a running clip value.
fn matrix_sum(c: &[i32], clip: i32) -> u16 {
    let (mut tmp, mut prev, mut ret) = (0i32, 0i32, 0i16);
    for &cur in c {
        tmp = tmp.wrapping_add(cur);
        if tmp > clip {
            ret = ret.wrapping_add(10);
            tmp = 0;
        } else {
            ret = ret.wrapping_add((cur > prev) as i16);
        }
        prev = cur;
    }
    ret as u16
}

fn matrix_iter(a: &mut [i16], b: &[i16], c: &mut [i32], val: i16) -> u16 {
    let clip = (val as i32) | 0xf000;
    let mut crc = 0;
    a.iter_mut().for_each(|x| *x = x.wrapping_add(val));
    for (c, &a) in c.iter_mut().zip(a.iter()) {
        *c = a as i32 * val as i32;
    }
    crc = crc16(matrix_sum(c, clip), crc);
    for i in 0..N {
        c[i] = (0..N).fold(0i32, |s, j| {
            s.wrapping_add(a[i * N + j] as i32 * b[j * N] as i32)
        });
    }
    crc = crc16(matrix_sum(&c[..N], clip), crc);
    for i in 0..N {
        for j in 0..N {
            c[i * N + j] = (0..N).fold(0i32, |s, k| {
                s.wrapping_add(a[i * N + k] as i32 * b[k * N + j] as i32)
            });
        }
    }
    crc = crc16(matrix_sum(c, clip), crc);
    for i in 0..N {
        for j in 0..N {
            c[i * N + j] = (0..N).fold(0i32, |s, k| {
                let t = a[i * N + k] as i32 * b[k * N + j] as i32;
                s.wrapping_add(((t >> 2) & 0xf) * ((t >> 5) & 0x7f))
            });
        }
    }
    crc = crc16(matrix_sum(c, clip), crc);
    a.iter_mut().for_each(|x| *x = x.wrapping_sub(val));
    crc
}

const START: usize = 0;
const INVALID: usize = 1;
const SIGN: usize = 2;
const INT: usize = 3;
const FLOAT: usize = 4;
const EXP: usize = 5;
const EXP_SIGN: usize = 6;
const SCI: usize = 7;

/// CoreMark's state machine: comma-separated tokens classified as integer, float, scientific
/// or invalid; counts final states and transitions.
fn scan(buf: &[u8], finals: &mut [u32; 8], trans: &mut [u32; 8]) {
    let mut p = 0;
    while p < buf.len() {
        let mut st = START;
        while p < buf.len() {
            let c = buf[p];
            p += 1;
            if c == b',' {
                break;
            }
            let digit = c.is_ascii_digit();
            let next = match st {
                START if digit => INT,
                START if c == b'+' || c == b'-' => SIGN,
                START | SIGN | INT if c == b'.' => FLOAT,
                SIGN | INT if digit => INT,
                FLOAT if digit => FLOAT,
                FLOAT if c == b'e' || c == b'E' => EXP,
                EXP if c == b'+' || c == b'-' => EXP_SIGN,
                EXP | EXP_SIGN | SCI if digit => SCI,
                _ => INVALID,
            };
            if next != st {
                trans[st] += 1;
            }
            st = next;
        }
        finals[st] += 1;
    }
}

fn state_iter(buf: &mut [u8], seed: u16) -> u16 {
    let mut crc = 0;
    let step = 3 + (seed % 5) as usize;
    for pass in 0..2 {
        let (mut finals, mut trans) = ([0u32; 8], [0u32; 8]);
        scan(buf, &mut finals, &mut trans);
        for (&f, &t) in finals.iter().zip(&trans) {
            crc = crc16(f as u16, crc16(t as u16, crc));
        }
        // Corrupt every step-th byte, then put it back after the second pass (as CoreMark).
        for b in buf.iter_mut().step_by(step) {
            *b ^= seed as u8 | (pass as u8);
        }
    }
    crc
}

fn coremark() -> u64 {
    let mut rng = Rng(0x5eed_0004);
    // The list: 128 nodes, data pseudo-random, index in order.
    let mut nodes: Vec<Node> = (0..128)
        .map(|i| Node {
            data: rng.next() as i16,
            idx: i as i16,
            next: if i == 127 { NIL } else { i + 1 },
        })
        .collect();
    let mut head = 0;
    let mut a: Vec<i16> = (0..N * N)
        .map(|_| (rng.next() % 2048) as i16 - 1024)
        .collect();
    let b: Vec<i16> = (0..N * N)
        .map(|_| (rng.next() % 2048) as i16 - 1024)
        .collect();
    let mut c = vec![0i32; N * N];
    const TOKENS: &[&str] = &[
        "5012", "1234", "-874", "+122", "35.54400", ".1234500", "-110.700", "+0.64400", "5.500e+3",
        "-.123e-2", "-87e+832", "+0.6e-12", "T0.3e-1F", "-T.T++Tq", "1T3.4e4z", "34.0e-T^",
    ];
    let mut text = Vec::new();
    for i in 0..256 {
        text.extend_from_slice(TOKENS[(rng.next() % TOKENS.len() as u64) as usize].as_bytes());
        if i < 255 {
            text.push(b',');
        }
    }
    let mut crc = 0u16;
    for it in 0..ITERATIONS {
        let seed = it.wrapping_mul(0x9e37) ^ 0x3415;
        crc = crc16(list_iter(&mut nodes, &mut head, seed), crc);
        crc = crc16(
            matrix_iter(&mut a, &b, &mut c, (seed & 0x7f) as i16 + 1),
            crc,
        );
        crc = crc16(state_iter(&mut text, seed), crc);
    }
    crc as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(d: [u8; 32]) -> String {
        d.iter().fold(String::new(), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
    }

    #[test]
    fn sha256_vectors() {
        let one = |data: &[u8]| {
            let mut h = Sha256::default();
            h.update(data);
            hex(h.finish())
        };
        assert_eq!(
            one(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            one(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        // Split updates give the same digest as one.
        let data = text(1000);
        let mut h = Sha256::default();
        for c in data.chunks(37) {
            h.update(c);
        }
        assert_eq!(hex(h.finish()), one(&data));
    }

    #[test]
    fn json_parses() {
        assert_eq!(
            parse_json(r#" {"a":[1,-2.5,3e2,true,null],"b":"x\"é"} "#),
            Some(Json::Obj(vec![
                (
                    "a".into(),
                    Json::Arr(vec![
                        Json::Num(1.0),
                        Json::Num(-2.5),
                        Json::Num(300.0),
                        Json::Bool(true),
                        Json::Null
                    ])
                ),
                ("b".into(), Json::Str("x\"é".into())),
            ]))
        );
        assert_eq!(parse_json("[1,]"), None);
        assert_eq!(parse_json("{\"a\" 1}"), None);
        let doc = json_doc(20);
        match parse_json(&doc) {
            Some(Json::Arr(items)) => assert_eq!(items.len(), 20),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn lz_round_trip() {
        for input in [
            Vec::new(),
            b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_vec(),
            text(300_000),
        ] {
            let packed = compress(&input);
            assert_eq!(decompress(&packed, 0).as_deref(), Some(&input[..]));
        }
        assert!(compress(&text(300_000)).len() < 150_000);
        assert_eq!(decompress(&[0x01, 0x05, 0x00], 0), None); // offset past the output
    }

    #[test]
    fn sort_orders_a_list() {
        let mut nodes: Vec<Node> = [5i16, -3, 9, 0, 5, 2]
            .iter()
            .enumerate()
            .map(|(i, &d)| Node {
                data: d,
                idx: i as i16,
                next: if i == 5 { NIL } else { i as u32 + 1 },
            })
            .collect();
        let mut n = sort(&mut nodes, 0, |a, b| a.data <= b.data);
        let mut seen = Vec::new();
        while n != NIL {
            seen.push((nodes[n as usize].data, nodes[n as usize].idx));
            n = nodes[n as usize].next;
        }
        assert_eq!(seen, [(-3, 1), (0, 3), (2, 5), (5, 0), (5, 4), (9, 2)]);
    }

    #[test]
    fn state_machine_classifies() {
        let (mut f, mut t) = ([0u32; 8], [0u32; 8]);
        scan(b"12,-1.5,3.0e+2,x,+", &mut f, &mut t);
        assert_eq!(
            (f[INT], f[FLOAT], f[SCI], f[INVALID], f[SIGN]),
            (1, 1, 1, 1, 1)
        );
    }
}
