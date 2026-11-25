//! Writing a packet-filter plugin for seOS (ADR-44), in Rust without std.
//!
//! `net` hands the plugin batches of frames: for each, its direction, its length and its first
//! 128 bytes (Ethernet, IP, TCP/UDP headers). The plugin answers each with a verdict: `PASS`,
//! `DROP`, or `MARK` (passed, and logged by `net`). A plugin is two functions:
//!
//! ```ignore
//! fn configure(text: &str) -> bool { /* the config file `fw plugin load` named */ true }
//! fn decide(p: &netfilter::Packet, now_us: u64) -> u8 { netfilter::PASS }
//! netfilter::export!(configure, decide);
//! ```
//!
//! `export!` makes what the host calls: `buffer` (64 KiB the host writes into), `init` (the
//! config) and `filter` (a batch). Build for `wasm32-wasip1` as a `cdylib`; no WASI is imported.
#![cfg_attr(not(test), no_std)]

pub const IN: u8 = 0;
pub const OUT: u8 = 1;
pub const PASS: u8 = 0;
pub const DROP: u8 = 1;
pub const MARK: u8 = 2;
pub const HEAD: usize = 128;
/// The room the host needs: a batch or a config file.
pub const BUFFER: usize = 64 << 10;

/// What starts a batch (as `abi::net::filter::Header`).
#[repr(C)]
pub struct Header {
    pub count: u32,
    pub seq: u32,
    pub now_us: u64,
}

/// One frame of a batch (as `abi::net::filter::Record`).
#[repr(C)]
pub struct Record {
    pub dir: u8,
    pub verdict: u8,
    pub len: u16,
    pub _pad: u32,
    pub head: [u8; HEAD],
}

/// An IP address: v4 in the last 4 bytes of 16 (`::ffff:a.b.c.d`), or v6.
pub type Addr = [u8; 16];

/// What a frame is, as far as its headers say.
pub struct Packet<'a> {
    pub dir: u8,
    /// The frame's whole length.
    pub len: u16,
    /// 6 TCP, 17 UDP, 1 ICMP, 58 ICMPv6; 0 when not IP.
    pub proto: u8,
    pub v6: bool,
    pub src: Addr,
    pub dst: Addr,
    /// 0 when the protocol has none.
    pub sport: u16,
    pub dport: u16,
    pub head: &'a [u8],
}

impl Packet<'_> {
    /// The other side: the sender of a frame in, the receiver of a frame out.
    pub fn remote(&self) -> &Addr {
        if self.dir == IN { &self.src } else { &self.dst }
    }
}

fn v4(b: &[u8]) -> Addr {
    let mut a = [0u8; 16];
    a[10] = 0xff;
    a[11] = 0xff;
    a[12..].copy_from_slice(&b[..4]);
    a
}

/// Reads the headers of record `r`.
pub fn packet(r: &Record) -> Packet<'_> {
    let h = &r.head[..];
    let mut p = Packet {
        dir: r.dir,
        len: r.len,
        proto: 0,
        v6: false,
        src: [0; 16],
        dst: [0; 16],
        sport: 0,
        dport: 0,
        head: h,
    };
    let l4 = match u16::from_be_bytes([h[12], h[13]]) {
        0x0800 => {
            p.proto = h[23];
            p.src = v4(&h[26..30]);
            p.dst = v4(&h[30..34]);
            14 + (h[14] & 15) as usize * 4
        }
        0x86dd => {
            p.v6 = true;
            p.src.copy_from_slice(&h[22..38]);
            p.dst.copy_from_slice(&h[38..54]);
            // Extension headers (hop-by-hop 0, routing 43, fragment 44, destination 60) come
            // before the transport's: walk them, as far as the 128 bytes go.
            let (mut next, mut at) = (h[20], 54);
            while matches!(next, 0 | 43 | 44 | 60) && at + 8 <= HEAD {
                let len = if next == 44 { 8 } else { (h[at + 1] as usize + 1) * 8 };
                next = h[at];
                at += len;
            }
            p.proto = next;
            at
        }
        _ => return p,
    };
    if (p.proto == 6 || p.proto == 17) && l4 + 4 <= HEAD {
        p.sport = u16::from_be_bytes([h[l4], h[l4 + 1]]);
        p.dport = u16::from_be_bytes([h[l4 + 2], h[l4 + 3]]);
    }
    p
}

/// `a.b.c.d/n` or an IPv6 `x:..:y/n` (a missing `/n`: the address alone): the network and the
/// prefix length in bits of the 16-byte form.
pub fn cidr(s: &str) -> Option<(Addr, u8)> {
    let (ip, len) = match s.split_once('/') {
        Some((ip, n)) => (ip, Some(n.parse::<u8>().ok()?)),
        None => (s, None),
    };
    if let Ok(a) = ip.parse::<core::net::Ipv4Addr>() {
        let n = len.unwrap_or(32);
        return (n <= 32).then(|| (v4(&a.octets()), 96 + n));
    }
    let a = ip.parse::<core::net::Ipv6Addr>().ok()?;
    let n = len.unwrap_or(128);
    (n <= 128).then(|| (a.octets(), n))
}

/// Whether `a` is in the network `(net, bits)`.
pub fn in_net(a: &Addr, (net, bits): &(Addr, u8)) -> bool {
    let full = (*bits / 8) as usize;
    if a[..full] != net[..full] {
        return false;
    }
    let rest = bits % 8;
    rest == 0 || (a[full] ^ net[full]) & (0xffu8 << (8 - rest)) == 0
}

/// `wasm32-wasip1` without std links no libc, so nothing else gives these (comparing arrays
/// needs them). Volatile reads: the loop must not become a call to itself.
///
/// # Safety
/// `a` and `b` are valid for `n` bytes.
#[cfg(target_arch = "wasm32")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn memcmp(a: *const core::ffi::c_void, b: *const core::ffi::c_void, n: usize) -> i32 {
    let (a, b) = (a.cast::<u8>(), b.cast::<u8>());
    let mut i = 0;
    while i < n {
        // SAFETY: the caller's.
        let (x, y) = unsafe { (a.add(i).read_volatile(), b.add(i).read_volatile()) };
        if x != y {
            return x as i32 - y as i32;
        }
        i += 1;
    }
    0
}

/// # Safety
/// As `memcmp`.
#[cfg(target_arch = "wasm32")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn bcmp(a: *const core::ffi::c_void, b: *const core::ffi::c_void, n: usize) -> i32 {
    // SAFETY: the caller's.
    unsafe { memcmp(a, b, n) }
}

#[cfg(target_arch = "wasm32")]
#[link(wasm_import_module = "seos")]
unsafe extern "C" {
    #[link_name = "log"]
    fn seos_log(ptr: *const u8, len: usize);
}

/// A line to the plugin's log (`/var/log/fw-plugin.log`).
pub fn log(line: &str) {
    #[cfg(target_arch = "wasm32")]
    // SAFETY: the host reads `len` bytes at `ptr`, which are valid for the call.
    unsafe {
        seos_log(line.as_ptr(), line.len())
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = line;
}

/// A line made in a stack buffer (no allocator): `write!` into it, then `log` its text.
pub struct Line {
    buf: [u8; 256],
    len: usize,
}

impl Line {
    pub fn new() -> Line {
        Line { buf: [0; 256], len: 0 }
    }
    pub fn text(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}

impl Default for Line {
    fn default() -> Line {
        Line::new()
    }
}

impl core::fmt::Write for Line {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let n = s.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

/// The plugin's exports, around `configure(text) -> bool` and `decide(&Packet, now_us) -> u8`.
#[macro_export]
macro_rules! export {
    ($configure:path, $decide:path) => {
        // Aligned: records are read in place.
        #[repr(C, align(8))]
        struct Buffer([u8; $crate::BUFFER]);
        static mut BUFFER: Buffer = Buffer([0; $crate::BUFFER]);

        #[panic_handler]
        fn panic(_: &core::panic::PanicInfo) -> ! {
            core::arch::wasm32::unreachable()
        }

        #[unsafe(no_mangle)]
        pub extern "C" fn buffer() -> *mut u8 {
            // SAFETY: the host and this module take turns on it (one call at a time).
            unsafe { core::ptr::addr_of_mut!(BUFFER.0).cast() }
        }

        #[unsafe(no_mangle)]
        pub extern "C" fn init(len: i32) -> i32 {
            // SAFETY: as in `buffer`; the host wrote `len` bytes (at most BUFFER).
            let all: &[u8; $crate::BUFFER] = unsafe { &*core::ptr::addr_of!(BUFFER.0) };
            let bytes = &all[..len as usize];
            match core::str::from_utf8(bytes) {
                Ok(text) if $configure(text) => 0,
                _ => 1,
            }
        }

        #[unsafe(no_mangle)]
        pub extern "C" fn filter(count: i32, now_us: i64) {
            let size = core::mem::size_of::<$crate::Header>();
            for i in 0..count as usize {
                let at = size + i * core::mem::size_of::<$crate::Record>();
                // SAFETY: the host wrote `count` records after the header, inside BUFFER.
                let r = unsafe {
                    &mut *core::ptr::addr_of_mut!(BUFFER.0)
                        .cast::<u8>()
                        .add(at)
                        .cast::<$crate::Record>()
                };
                r.verdict = $decide(&$crate::packet(r), now_us as u64);
            }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(frame: &[u8]) -> Record {
        let mut r = Record { dir: IN, verdict: PASS, len: frame.len() as u16, _pad: 0, head: [0; HEAD] };
        r.head[..frame.len()].copy_from_slice(frame);
        r
    }

    #[test]
    fn ipv4_with_options() {
        let mut f = [0u8; 64];
        f[12..14].copy_from_slice(&[0x08, 0x00]);
        f[14] = 0x46; // version 4, IHL 6: 4 bytes of options
        f[23] = 6;
        f[26..30].copy_from_slice(&[10, 0, 2, 2]);
        f[30..34].copy_from_slice(&[10, 0, 2, 15]);
        f[38..42].copy_from_slice(&[0x1f, 0x90, 0x00, 0x50]); // 8080 -> 80
        let r = record(&f);
        let p = packet(&r);
        assert_eq!((p.proto, p.sport, p.dport), (6, 8080, 80));
        assert!(in_net(p.remote(), &cidr("10.0.2.0/24").unwrap()));
    }

    #[test]
    fn ipv6_extension_headers() {
        // Hop-by-hop (8 bytes), then UDP 5353 -> 53.
        let mut f = [0u8; 80];
        f[12..14].copy_from_slice(&[0x86, 0xdd]);
        f[20] = 0;
        f[38] = 0xfe;
        f[54] = 17; // the hop-by-hop header's next header: UDP
        f[55] = 0;
        f[62..66].copy_from_slice(&[0x14, 0xe9, 0x00, 0x35]);
        let r = record(&f);
        let p = packet(&r);
        assert_eq!((p.proto, p.sport, p.dport), (17, 5353, 53));
        assert!(in_net(&p.dst, &cidr("fe00::/8").unwrap()));
        // A fragment header (8 bytes), then TCP 443 -> 50000.
        let mut f = [0u8; 80];
        f[12..14].copy_from_slice(&[0x86, 0xdd]);
        f[20] = 44;
        f[54] = 6;
        f[62..66].copy_from_slice(&[0x01, 0xbb, 0xc3, 0x50]);
        let r = record(&f);
        let p = packet(&r);
        assert_eq!((p.proto, p.sport, p.dport), (6, 443, 50000));
    }
}
