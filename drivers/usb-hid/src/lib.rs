//! USB HID input: boot-protocol keyboards turned into the bytes a terminal
//! sends (US layout), and pointers (tablets, mice) read through just enough of their report
//! descriptor to find the buttons, X, Y and the wheel.
#![no_std]

extern crate alloc;

use alloc::vec::Vec;

const SHIFT: u8 = 0x22; // left or right shift
const CTRL: u8 = 0x11;
const ALT: u8 = 0x44;
const CAPS_LOCK: u8 = 0x39;

/// Usages 0x04..=0x38 without and with Shift (US layout).
const PLAIN: &[u8; 53] = b"abcdefghijklmnopqrstuvwxyz1234567890\r\x1b\x7f\t -=[]\\#;'`,./";
const SHIFTED: &[u8; 53] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ!@#$%^&*()\r\x1b\x7f\t _+{}|~:\"~<>?";

/// A boot-protocol keyboard: 8-byte reports (modifiers, reserved, six pressed keys).
#[derive(Default)]
pub struct Keyboard {
    prev: [u8; 6],
    caps: bool,
    mods: u8,
}

impl Keyboard {
    /// Appends to `out` the bytes for the keys newly pressed in `report`. Returns the usage of
    /// the key that should repeat while held (the last one pressed), if any is still held.
    pub fn report(&mut self, report: &[u8], out: &mut Vec<u8>) -> Option<u8> {
        if report.len() < 8 || report[2] == 1 {
            return None; // short, or the "too many keys" report
        }
        self.mods = report[0];
        let keys = &report[2..8];
        let mut repeat = None;
        for &k in keys.iter().filter(|&&k| k > 3) {
            if !self.prev.contains(&k) {
                if k == CAPS_LOCK {
                    self.caps = !self.caps;
                } else {
                    self.bytes(k, out);
                    repeat = Some(k);
                }
            }
        }
        // A key still held keeps repeating if nothing new was pressed.
        let held = keys
            .iter()
            .rev()
            .find(|&&k| k > 3 && k != CAPS_LOCK)
            .copied();
        self.prev.copy_from_slice(keys);
        repeat.or(held)
    }

    /// The bytes of key `usage` with the current modifiers.
    pub fn bytes(&self, usage: u8, out: &mut Vec<u8>) {
        let shift = self.mods & SHIFT != 0;
        let seq: &[u8] = match usage {
            0x04..=0x38 => {
                let i = (usage - 0x04) as usize;
                let letter = usage <= 0x1d;
                let upper = shift ^ (letter && self.caps);
                let c = if upper { SHIFTED[i] } else { PLAIN[i] };
                if self.mods & CTRL != 0 && c.is_ascii_alphabetic() {
                    out.push(c.to_ascii_lowercase() - b'a' + 1); // Ctrl+A..Z
                    return;
                }
                if self.mods & ALT != 0 {
                    out.push(0x1b); // Alt sends ESC first, as terminals do
                }
                out.push(c);
                return;
            }
            0x3a..=0x3d => &[0x1b, b'O', b'P' + (usage - 0x3a)], // F1-F4
            0x3e => b"\x1b[15~",
            0x3f => b"\x1b[17~",
            0x40 => b"\x1b[18~",
            0x41 => b"\x1b[19~",
            0x42 => b"\x1b[20~",
            0x43 => b"\x1b[21~",
            0x44 => b"\x1b[23~",
            0x45 => b"\x1b[24~",
            0x49 => b"\x1b[2~", // Insert
            0x4a => b"\x1b[H",  // Home
            0x4b => b"\x1b[5~", // Page Up
            0x4c => b"\x1b[3~", // Delete
            0x4d => b"\x1b[F",  // End
            0x4e => b"\x1b[6~", // Page Down
            0x4f => b"\x1b[C",
            0x50 => b"\x1b[D",
            0x51 => b"\x1b[B",
            0x52 => b"\x1b[A",
            0x58 => b"\r", // keypad Enter
            _ => &[],
        };
        out.extend_from_slice(seq);
    }
}

/// The longest report read, in bits (8 KiB; a full-speed report is at most 64 bytes). Fields
/// past it are ignored: a device's descriptor is untrusted (a `Report Count` of
/// 2^32 with a size of 0 kept `parse` looping).
const MAX_REPORT_BITS: u32 = 8 * 1024 * 8;

/// Where a field is in a report: bit offset and width.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct Field {
    bit: u32,
    size: u32,
}

impl Field {
    fn read(&self, r: &[u8]) -> u32 {
        let mut v = 0u32;
        for b in 0..self.size.min(32) {
            let at = self.bit + b;
            if r.get(at as usize / 8)
                .is_some_and(|byte| byte >> (at % 8) & 1 != 0)
            {
                v |= 1 << b;
            }
        }
        v
    }
}

/// A pointer's report layout.
#[derive(Default, Debug)]
pub struct Pointer {
    report_id: Option<u8>,
    buttons: [Option<Field>; 3],
    x: Field,
    y: Field,
    wheel: Option<Field>,
    /// Logical maximum of X and Y (absolute coordinates: 0..=max).
    pub max: (u32, u32),
    pub absolute: bool,
}

/// One pointer report: position (absolute, 0..=`Pointer::max`), buttons (bit 0 left, 1 right,
/// 2 middle), wheel steps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mouse {
    pub x: u32,
    pub y: u32,
    pub buttons: u8,
    pub wheel: i8,
}

impl Pointer {
    /// Reads a report descriptor: the input fields of the report that has X and Y.
    pub fn parse(desc: &[u8]) -> Option<Pointer> {
        let (mut page, mut size, mut count, mut id, mut lmax) = (0u32, 0u32, 0u32, None, 0u32);
        let mut usages: Vec<u32> = Vec::new();
        let (mut umin, mut umax) = (None, None);
        // Bit offset of the next input field, per report ID.
        let mut offsets: Vec<(Option<u8>, u32)> = Vec::new();
        let mut p = Pointer::default();
        let mut found = false;
        let mut i = 0;
        while i < desc.len() {
            let prefix = desc[i];
            let len = [0, 1, 2, 4][(prefix & 3) as usize];
            let data = desc.get(i + 1..i + 1 + len)?;
            let v = data.iter().rev().fold(0u32, |a, &b| a << 8 | b as u32);
            i += 1 + len;
            match prefix & 0xfc {
                0x04 => page = v,
                0x74 => size = v,
                0x94 => count = v,
                0x84 => id = Some(v as u8),
                0x24 => lmax = v,
                0x08 => usages.push(if len == 4 { v } else { page << 16 | v }),
                0x18 => umin = Some(page << 16 | v),
                0x28 => umax = Some(page << 16 | v),
                // Input main item.
                0x80 => {
                    let at = match offsets.iter_mut().find(|o| o.0 == id) {
                        Some(o) => o,
                        None => {
                            offsets.push((id, 0));
                            offsets.last_mut().unwrap()
                        }
                    };
                    let constant = v & 1 != 0;
                    for n in 0..count.min(MAX_REPORT_BITS) {
                        if at.1 > MAX_REPORT_BITS {
                            break;
                        }
                        let usage = match (usages.get(n as usize), umin, umax) {
                            (Some(&u), _, _) => Some(u),
                            (None, Some(lo), Some(hi)) => lo.checked_add(n).filter(|&u| u <= hi),
                            _ => None,
                        }
                        .or_else(|| usages.last().copied());
                        let f = Field { bit: at.1, size };
                        at.1 = at.1.saturating_add(size);
                        if constant {
                            continue;
                        }
                        match usage {
                            Some(0x01_0030) => {
                                (p.x, p.max.0, p.absolute) = (f, lmax, v & 4 == 0);
                                p.report_id = id;
                                found = true;
                            }
                            Some(0x01_0031) => (p.y, p.max.1) = (f, lmax),
                            Some(0x01_0038) => p.wheel = Some(f),
                            Some(u @ 0x09_0001..=0x09_0003) => {
                                p.buttons[(u - 0x09_0001) as usize] = Some(f)
                            }
                            _ => {}
                        }
                    }
                    usages.clear();
                    (umin, umax) = (None, None);
                }
                // Other main items (collections, outputs, features) end the local usages.
                0x90 | 0xb0 | 0xa0 | 0xc0 => {
                    usages.clear();
                    (umin, umax) = (None, None);
                }
                _ => {}
            }
        }
        found.then_some(p)
    }

    /// Decodes one report, `None` if it is another report ID.
    pub fn report(&self, r: &[u8]) -> Option<Mouse> {
        let r = match self.report_id {
            Some(id) => r.strip_prefix(&[id])?,
            None => r,
        };
        let mut buttons = 0;
        for (n, b) in self.buttons.iter().enumerate() {
            if b.is_some_and(|f| f.read(r) != 0) {
                buttons |= 1 << n;
            }
        }
        let wheel = self.wheel.map_or(0, |f| {
            let v = f.read(r);
            // Sign-extend the field (as read: at most 32 bits; none is 0).
            let shift = 32 - f.size.clamp(1, 32);
            ((v << shift) as i32 >> shift) as i8
        });
        Some(Mouse {
            x: self.x.read(r),
            y: self.y.read(r),
            buttons,
            wheel,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn keyboard_letters_shift_ctrl_and_arrows() {
        let mut k = Keyboard::default();
        let mut out = Vec::new();
        assert_eq!(k.report(&[0, 0, 0x0b, 0, 0, 0, 0, 0], &mut out), Some(0x0b)); // h
        assert_eq!(
            k.report(&[SHIFT & 2, 0, 0x0b, 0x0c, 0, 0, 0, 0], &mut out),
            Some(0x0c)
        ); // I
        k.report(&[0, 0, 0, 0, 0, 0, 0, 0], &mut out);
        k.report(&[1, 0, 0x06, 0, 0, 0, 0, 0], &mut out); // Ctrl+C
        k.report(&[0, 0, 0x52, 0, 0, 0, 0, 0], &mut out); // Up
        k.report(&[0, 0, 0x28, 0, 0, 0, 0, 0], &mut out); // Enter
        assert_eq!(out, b"hI\x03\x1b[A\r");
    }

    #[test]
    fn caps_lock_shifts_letters_only() {
        let mut k = Keyboard::default();
        let mut out = Vec::new();
        k.report(&[0, 0, CAPS_LOCK, 0, 0, 0, 0, 0], &mut out);
        k.report(&[0, 0, 0, 0, 0, 0, 0, 0], &mut out);
        k.report(&[0, 0, 0x04, 0x1e, 0, 0, 0, 0], &mut out); // a 1
        assert_eq!(out, b"A1");
    }

    #[test]
    fn held_key_repeats_until_released() {
        let mut k = Keyboard::default();
        let mut out = Vec::new();
        assert_eq!(k.report(&[0, 0, 0x04, 0, 0, 0, 0, 0], &mut out), Some(0x04));
        assert_eq!(k.report(&[2, 0, 0x04, 0, 0, 0, 0, 0], &mut out), Some(0x04));
        assert_eq!(k.report(&[0, 0, 0, 0, 0, 0, 0, 0], &mut out), None);
    }

    /// QEMU's usb-tablet report descriptor.
    const TABLET: &[u8] = &[
        0x05, 0x01, 0x09, 0x02, 0xa1, 0x01, 0x09, 0x01, 0xa1, 0x00, 0x05, 0x09, 0x19, 0x01, 0x29,
        0x03, 0x15, 0x00, 0x25, 0x01, 0x95, 0x03, 0x75, 0x01, 0x81, 0x02, 0x95, 0x01, 0x75, 0x05,
        0x81, 0x01, 0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x15, 0x00, 0x26, 0xff, 0x7f, 0x35, 0x00,
        0x46, 0xff, 0x7f, 0x75, 0x10, 0x95, 0x02, 0x81, 0x02, 0x05, 0x01, 0x09, 0x38, 0x15, 0x81,
        0x25, 0x7f, 0x35, 0x00, 0x45, 0x00, 0x75, 0x08, 0x95, 0x01, 0x81, 0x06, 0xc0, 0xc0,
    ];

    #[test]
    fn tablet_descriptor_and_report() {
        let p = Pointer::parse(TABLET).unwrap();
        assert!(p.absolute);
        assert_eq!(p.max, (32767, 32767));
        // Left button, x = 0x1234, y = 0x4000, wheel -1.
        let m = p.report(&[1, 0x34, 0x12, 0x00, 0x40, 0xff]).unwrap();
        assert_eq!(
            m,
            Mouse {
                x: 0x1234,
                y: 0x4000,
                buttons: 1,
                wheel: -1
            }
        );
    }

    #[test]
    fn report_ids_are_checked() {
        // The same descriptor with report ID 2 before the buttons.
        let mut d = vec![0x05, 0x01, 0x09, 0x02, 0xa1, 0x01, 0x85, 0x02];
        d.extend_from_slice(&TABLET[6..]);
        let p = Pointer::parse(&d).unwrap();
        assert!(p.report(&[1, 1, 0, 0, 0, 0, 0]).is_none());
        assert_eq!(p.report(&[2, 4, 1, 0, 2, 0, 0]).unwrap().buttons, 4);
    }

    /// The hang the fuzz test found: Usage X, Report Size 0, Report Count 2^32 - 1, Input.
    #[test]
    fn huge_report_count_ends() {
        let d = [
            0x05, 0x01, 0x09, 0x30, 0x75, 0x00, 0x97, 0xff, 0xff, 0xff, 0xff, 0x81, 0x02,
        ];
        let p = Pointer::parse(&d).unwrap();
        assert_eq!(p.report(&[0xff; 8]).unwrap().x, 0);
    }

    /// what a device sends is untrusted. Descriptors mutated from a real one (or
    /// random), and random reports of any length, never panic the parser or the readers.
    #[test]
    fn fuzz_descriptors_and_reports() {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut rand = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let mut k = Keyboard::default();
        let mut out = Vec::new();
        for round in 0..200_000 {
            let mut d = if round % 4 == 0 {
                (0..rand() % 96).map(|_| rand() as u8).collect()
            } else {
                TABLET.to_vec()
            };
            for _ in 0..rand() % 4 {
                if !d.is_empty() {
                    let i = rand() as usize % d.len();
                    d[i] = rand() as u8;
                }
            }
            d.truncate(rand() as usize % (d.len() + 1));
            let r: Vec<u8> = (0..rand() % 24).map(|_| rand() as u8).collect();
            if let Some(p) = Pointer::parse(&d) {
                let _ = p.report(&r);
            }
            out.clear();
            if let Some(key) = k.report(&r, &mut out) {
                k.bytes(key, &mut out);
            }
        }
    }
}
