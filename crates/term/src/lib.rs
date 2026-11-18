//! The graphical console's terminal: a grid of character cells fed with every
//! program's output, understanding the ANSI subset the shell and `edit` use. `ui` draws it.
//!
//! Handled: UTF-8 (combining marks join the previous cell); CR, LF (as CR LF), BS, TAB; SGR 0, 1,
//! 7, 22, 27, 30-37, 39, 40-47, 49, 90-97, 100-107; cursor up/down/forward/back (`A`-`D`),
//! position (`H`, `f`), column (`G`), row (`d`); erase in display/line (`J`, `K`); save and restore
//! (`ESC 7`/`ESC 8`, `CSI s`/`CSI u`); cursor shown/hidden (`?25h`/`?25l`); the cursor position
//! report (`6n`), answered in `replies`. Everything else is ignored.
#![no_std]

extern crate alloc;

use alloc::vec;
use alloc::vec::Vec;

/// VGA-like colours, XRGB8888: 0-7 normal, 8-15 bright.
pub const PALETTE: [u32; 16] = [
    0x000000, 0xaa0000, 0x00aa00, 0xaa5500, 0x0000aa, 0xaa00aa, 0x00aaaa, 0xaaaaaa, //
    0x555555, 0xff5555, 0x55ff55, 0xffff55, 0x5555ff, 0xff55ff, 0x55ffff, 0xffffff,
];
const FG: u8 = 7;
const BG: u8 = 0;
const MAX_PARAMS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    /// A combining mark drawn over `ch` ('\0': none).
    pub mark: char,
    /// Palette indices.
    pub fg: u8,
    pub bg: u8,
}

const BLANK: Cell = Cell {
    ch: ' ',
    mark: '\0',
    fg: FG,
    bg: BG,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Ground,
    Esc,
    Csi,
    Utf8 { left: u8, code: u32 },
}

pub struct Term {
    pub cols: usize,
    pub rows: usize,
    pub cells: Vec<Cell>,
    /// The cursor; `x == cols` means the next character wraps first.
    pub x: usize,
    pub y: usize,
    pub cursor_shown: bool,
    saved: (usize, usize),
    fg: u8,
    bg: u8,
    bold: bool,
    reverse: bool,
    state: State,
    params: [u16; MAX_PARAMS],
    count: usize,
    private: bool,
    /// Rows scrolled off the top since `take_damage`, and the rows changed since (after the
    /// scrolling: row numbers of the current grid), as a range.
    scrolled: usize,
    damage: Option<(usize, usize)>,
    /// Answers to send back as input (cursor position reports).
    pub replies: Vec<u8>,
    /// The sequence just finished was answered here (`6n`): it should not reach other
    /// terminals, which would answer too.
    pub swallowed: bool,
}

impl Term {
    pub fn new(cols: usize, rows: usize) -> Term {
        Term {
            cols,
            rows,
            cells: vec![BLANK; cols * rows],
            x: 0,
            y: 0,
            cursor_shown: true,
            saved: (0, 0),
            fg: FG,
            bg: BG,
            bold: false,
            reverse: false,
            state: State::Ground,
            params: [0; MAX_PARAMS],
            count: 0,
            private: false,
            scrolled: 0,
            damage: Some((0, rows)),
            replies: Vec::new(),
            swallowed: false,
        }
    }

    /// A new size; the text keeps its place from the top left.
    pub fn resize(&mut self, cols: usize, rows: usize) {
        let mut cells = vec![BLANK; cols * rows];
        for y in 0..rows.min(self.rows) {
            for x in 0..cols.min(self.cols) {
                cells[y * cols + x] = self.cells[y * self.cols + x];
            }
        }
        (self.cols, self.rows, self.cells) = (cols, rows, cells);
        self.x = self.x.min(cols);
        self.y = self.y.min(rows - 1);
        self.scrolled = 0;
        self.damage = Some((0, rows));
    }

    /// Whether no escape sequence or UTF-8 character is half read.
    pub fn idle(&self) -> bool {
        self.state == State::Ground
    }

    /// Rows scrolled off and rows changed since the last call (see the fields).
    pub fn take_damage(&mut self) -> (usize, Option<(usize, usize)>) {
        let d = (self.scrolled, self.damage);
        (self.scrolled, self.damage) = (0, None);
        d
    }

    /// Marks the whole grid for drawing again.
    pub fn damage_all(&mut self) {
        self.damage = Some((0, self.rows));
    }

    fn touch(&mut self, y: usize) {
        let y = y.min(self.rows - 1);
        self.damage = Some(match self.damage {
            Some((a, b)) => (a.min(y), b.max(y + 1)),
            None => (y, y + 1),
        });
    }

    fn touch_rows(&mut self, a: usize, b: usize) {
        if a < b {
            self.touch(a);
            self.touch(b - 1);
        }
    }

    pub fn feed(&mut self, b: u8) {
        self.swallowed = false;
        // The cursor's old row and new row both need drawing.
        let row = self.y;
        match self.state {
            State::Ground => self.ground(b),
            State::Esc => self.esc(b),
            State::Csi => self.csi(b),
            State::Utf8 { left, code } => {
                if b & 0xc0 != 0x80 {
                    self.state = State::Ground;
                    self.print('\u{fffd}');
                    return self.feed(b);
                }
                let code = code << 6 | (b & 0x3f) as u32;
                if left == 1 {
                    self.state = State::Ground;
                    self.print(char::from_u32(code).unwrap_or('\u{fffd}'));
                } else {
                    self.state = State::Utf8 {
                        left: left - 1,
                        code,
                    };
                }
            }
        }
        if self.y != row {
            self.touch(row.saturating_sub(self.scrolled.min(row)));
        }
        self.touch(self.y);
    }

    fn ground(&mut self, b: u8) {
        match b {
            0x1b => self.state = State::Esc,
            b'\r' => self.x = 0,
            b'\n' | 0x0b | 0x0c => {
                self.x = 0;
                self.line_feed();
            }
            0x08 => self.x = self.x.min(self.cols - 1).saturating_sub(1),
            b'\t' => self.x = ((self.x / 8 + 1) * 8).min(self.cols - 1),
            0x20..=0x7e => self.print(b as char),
            0xc2..=0xdf => {
                self.state = State::Utf8 {
                    left: 1,
                    code: (b & 0x1f) as u32,
                }
            }
            0xe0..=0xef => {
                self.state = State::Utf8 {
                    left: 2,
                    code: (b & 0x0f) as u32,
                }
            }
            0xf0..=0xf4 => {
                self.state = State::Utf8 {
                    left: 3,
                    code: (b & 0x07) as u32,
                }
            }
            0x80..=0xff => self.print('\u{fffd}'),
            _ => {}
        }
    }

    fn esc(&mut self, b: u8) {
        self.state = State::Ground;
        match b {
            b'[' => {
                (self.params, self.count, self.private) = ([0; MAX_PARAMS], 0, false);
                self.state = State::Csi;
            }
            b'7' => self.saved = (self.x, self.y),
            b'8' => (self.x, self.y) = self.saved,
            b'c' => *self = Term::new(self.cols, self.rows),
            _ => {}
        }
    }

    fn csi(&mut self, b: u8) {
        match b {
            b'0'..=b'9' => {
                let i = self.count.max(1) - 1;
                if self.count == 0 {
                    self.count = 1;
                }
                if i < MAX_PARAMS {
                    self.params[i] = self.params[i]
                        .saturating_mul(10)
                        .saturating_add((b - b'0') as u16);
                }
            }
            b';' => self.count = (self.count.max(1) + 1).min(MAX_PARAMS + 1),
            b'?' => self.private = true,
            0x40..=0x7e => {
                self.state = State::Ground;
                self.command(b);
            }
            // Intermediate bytes and the like: not used here.
            _ => {}
        }
    }

    /// Parameter `i`, `default` when missing or 0.
    fn param(&self, i: usize, default: usize) -> usize {
        match self.params.get(i) {
            Some(&p) if i < self.count && p != 0 => p as usize,
            _ => default,
        }
    }

    fn command(&mut self, b: u8) {
        let n = self.param(0, 1);
        let (cols, rows) = (self.cols, self.rows);
        match b {
            b'A' => self.y = self.y.saturating_sub(n),
            b'B' => self.y = (self.y + n).min(rows - 1),
            b'C' => self.x = (self.x + n).min(cols - 1),
            b'D' => self.x = self.x.min(cols - 1).saturating_sub(n),
            b'G' => self.x = n.min(cols) - 1,
            b'd' => self.y = n.min(rows) - 1,
            b'H' | b'f' => {
                self.y = n.min(rows) - 1;
                self.x = self.param(1, 1).min(cols) - 1;
            }
            b'J' => {
                let here = self.y * cols + self.x.min(cols);
                let (a, z) = match self.param(0, 0) {
                    0 => (here, cols * rows),
                    1 => (0, (here + 1).min(cols * rows)),
                    _ => (0, cols * rows),
                };
                self.erase(a, z);
            }
            b'K' => {
                let (line, x) = (self.y * cols, self.x.min(cols));
                let (a, z) = match self.param(0, 0) {
                    0 => (line + x, line + cols),
                    1 => (line, (line + x + 1).min(line + cols)),
                    _ => (line, line + cols),
                };
                self.erase(a, z);
            }
            b'm' => self.sgr(),
            b'n' if self.param(0, 0) == 6 => {
                let r = alloc::format!("\x1b[{};{}R", self.y + 1, self.x.min(cols - 1) + 1);
                self.replies.extend_from_slice(r.as_bytes());
                self.swallowed = true;
            }
            b's' => self.saved = (self.x, self.y),
            b'u' => (self.x, self.y) = self.saved,
            b'h' | b'l' if self.private && self.param(0, 0) == 25 => {
                self.cursor_shown = b == b'h';
            }
            _ => {}
        }
    }

    fn sgr(&mut self) {
        for i in 0..self.count.clamp(1, MAX_PARAMS) {
            match self.params[i] {
                0 => (self.fg, self.bg, self.bold, self.reverse) = (FG, BG, false, false),
                1 => self.bold = true,
                22 => self.bold = false,
                7 => self.reverse = true,
                27 => self.reverse = false,
                p @ 30..=37 => self.fg = (p - 30) as u8,
                39 => self.fg = FG,
                p @ 40..=47 => self.bg = (p - 40) as u8,
                49 => self.bg = BG,
                p @ 90..=97 => self.fg = (p - 90 + 8) as u8,
                p @ 100..=107 => self.bg = (p - 100 + 8) as u8,
                _ => {}
            }
        }
    }

    /// The colours new text gets.
    fn colours(&self) -> (u8, u8) {
        let fg = if self.bold && self.fg < 8 {
            self.fg + 8
        } else {
            self.fg
        };
        if self.reverse {
            (self.bg, fg)
        } else {
            (fg, self.bg)
        }
    }

    fn erase(&mut self, a: usize, z: usize) {
        let (_, bg) = self.colours();
        for c in &mut self.cells[a..z] {
            *c = Cell { bg, ..BLANK };
        }
        self.touch_rows(a / self.cols, z.div_ceil(self.cols));
    }

    fn print(&mut self, ch: char) {
        if font::is_combining(ch) {
            if self.x > 0 {
                let i = self.y * self.cols + self.x - 1;
                self.cells[i].mark = ch;
            }
            return;
        }
        if self.x >= self.cols {
            self.x = 0;
            self.line_feed();
        }
        let (fg, bg) = self.colours();
        self.cells[self.y * self.cols + self.x] = Cell {
            ch,
            mark: '\0',
            fg,
            bg,
        };
        self.x += 1;
    }

    fn line_feed(&mut self) {
        if self.y + 1 < self.rows {
            self.y += 1;
            return;
        }
        let cols = self.cols;
        self.cells.copy_within(cols.., 0);
        let (_, bg) = self.colours();
        let last = self.cells.len() - cols;
        for c in &mut self.cells[last..] {
            *c = Cell { bg, ..BLANK };
        }
        self.scrolled += 1;
        self.damage = self
            .damage
            .map(|(a, b)| (a.saturating_sub(1), b.saturating_sub(1)));
        if self.damage == Some((0, 0)) {
            self.damage = None;
        }
        self.touch(self.rows - 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(t: &mut Term, s: &str) {
        s.bytes().for_each(|b| t.feed(b));
    }

    fn row(t: &Term, y: usize) -> alloc::string::String {
        t.cells[y * t.cols..(y + 1) * t.cols]
            .iter()
            .map(|c| c.ch)
            .collect()
    }

    #[test]
    fn text_and_wrap() {
        let mut t = Term::new(4, 2);
        feed(&mut t, "abcde\nxy");
        // "abcd" filled row 0; "e" wrapped; the newline scrolled "abcd" away.
        assert_eq!((row(&t, 0).as_str(), row(&t, 1).as_str()), ("e   ", "xy  "));
        assert_eq!((t.x, t.y), (2, 1));
        assert_eq!(t.take_damage().0, 1);
    }

    #[test]
    fn utf8_and_marks() {
        let mut t = Term::new(8, 1);
        feed(&mut t, "Việt e\u{301}");
        assert!(row(&t, 0).starts_with("Việt e"));
        assert_eq!(t.cells[5].mark, '\u{301}');
        feed(&mut t, "\u{1b}[H");
        t.feed(0xff);
        assert_eq!(t.cells[0].ch, '\u{fffd}');
    }

    #[test]
    fn sequences() {
        let mut t = Term::new(10, 5);
        feed(&mut t, "\x1b[2J\x1b[3;4Hx\x1b[1;31my\x1b[0m");
        assert_eq!(t.cells[2 * 10 + 3].ch, 'x');
        assert_eq!(t.cells[2 * 10 + 4].fg, 9);
        feed(&mut t, "\x1b7\x1b[999;999H\x1b[6n");
        assert_eq!(t.replies, b"\x1b[5;10R");
        assert!(t.swallowed && t.idle());
        feed(&mut t, "\x1b8");
        assert_eq!((t.x, t.y), (5, 2));
        feed(&mut t, "Q\x1b[D\x1b[K\x1b[A\x1b[2D\x1b[7mz\x1b[?25l");
        assert_eq!((t.cells[2 * 10 + 4].ch, t.cells[2 * 10 + 5].ch), ('y', ' '));
        assert_eq!((t.cells[10 + 3].ch, t.cells[10 + 3].bg), ('z', 7));
        assert!(!t.cursor_shown);
    }

    #[test]
    fn damage_follows_scrolling() {
        let mut t = Term::new(4, 3);
        t.take_damage();
        feed(&mut t, "a\nb\nc\nd");
        let (scrolled, rows) = t.take_damage();
        assert_eq!(scrolled, 1);
        assert_eq!(rows, Some((0, 3)));
        feed(&mut t, "e");
        assert_eq!(t.take_damage(), (0, Some((2, 3))));
    }
}
