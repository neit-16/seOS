//! Keys from the terminal bytes a keyboard sends (`docs/ipc/ui.md`): UTF-8 characters, control
//! keys, escape sequences.

/// One key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    Backspace,
    Delete,
    Tab,
    Esc,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
    /// Ctrl + a letter (`'a'`…`'z'`).
    Ctrl(char),
}

/// Turns bytes into keys. A lone Esc is told from the start of a sequence by `last`: the
/// keyboard sends a whole sequence at once, so an ESC that ends what it sent is the Esc key.
#[derive(Default)]
pub struct KeyDecoder {
    seq: [u8; 8],
    len: usize,
    utf8: (u32, u8),
}

impl KeyDecoder {
    pub fn feed(&mut self, b: u8, last: bool) -> Option<Key> {
        if self.len > 0 {
            if self.len < self.seq.len() {
                self.seq[self.len] = b;
                self.len += 1;
            }
            // ESC [ … final, ESC O final.
            let done = match self.seq[1] {
                b'[' => self.len > 2 && (0x40..=0x7e).contains(&b),
                b'O' => self.len > 2,
                _ => true,
            };
            if !done {
                return None;
            }
            let key = match &self.seq[1..self.len] {
                b"[A" | b"OA" => Some(Key::Up),
                b"[B" | b"OB" => Some(Key::Down),
                b"[C" | b"OC" => Some(Key::Right),
                b"[D" | b"OD" => Some(Key::Left),
                b"[H" | b"OH" | b"[1~" => Some(Key::Home),
                b"[F" | b"OF" | b"[4~" => Some(Key::End),
                b"[3~" => Some(Key::Delete),
                b"[5~" => Some(Key::PageUp),
                b"[6~" => Some(Key::PageDown),
                _ => None,
            };
            self.len = 0;
            return key;
        }
        if self.utf8.1 > 0 {
            self.utf8 = (self.utf8.0 << 6 | (b & 0x3f) as u32, self.utf8.1 - 1);
            return (self.utf8.1 == 0)
                .then(|| Key::Char(char::from_u32(self.utf8.0).unwrap_or('\u{fffd}')));
        }
        match b {
            0x1b if last => Some(Key::Esc),
            0x1b => {
                (self.seq[0], self.len) = (b, 1);
                None
            }
            b'\r' | b'\n' => Some(Key::Enter),
            0x7f | 0x08 => Some(Key::Backspace),
            b'\t' => Some(Key::Tab),
            0x01..=0x1a => Some(Key::Ctrl((b'a' + b - 1) as char)),
            0x20..=0x7e => Some(Key::Char(b as char)),
            0xc0..=0xdf => {
                self.utf8 = ((b & 0x1f) as u32, 1);
                None
            }
            0xe0..=0xef => {
                self.utf8 = ((b & 0x0f) as u32, 2);
                None
            }
            0xf0..=0xf7 => {
                self.utf8 = ((b & 0x07) as u32, 3);
                None
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(bytes: &[u8]) -> alloc::vec::Vec<Key> {
        let mut d = KeyDecoder::default();
        let n = bytes.len();
        bytes
            .iter()
            .enumerate()
            .filter_map(|(i, &b)| d.feed(b, i + 1 == n))
            .collect()
    }

    #[test]
    fn decodes() {
        assert_eq!(keys(b"a\r"), [Key::Char('a'), Key::Enter]);
        assert_eq!(keys(b"\x1b[A"), [Key::Up]);
        assert_eq!(keys(b"\x1b[3~"), [Key::Delete]);
        assert_eq!(keys(b"\x1b"), [Key::Esc]);
        assert_eq!(keys(b"\x13"), [Key::Ctrl('s')]);
        assert_eq!(keys("ệ".as_bytes()), [Key::Char('ệ')]);
    }
}
