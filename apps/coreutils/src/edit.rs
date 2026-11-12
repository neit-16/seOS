//! `edit <file>`: a full-screen editor in the style of nano. The file is held in RAM
//! (at most 4 MiB) as lines of UTF-8; the screen is redrawn with ANSI escapes after each batch
//! of keys. Ctrl+S saves, Ctrl+Q quits (twice if there are unsaved changes), Ctrl+F finds.

use alloc::string::String;
use alloc::vec::Vec;

use cmdline::{Decoder, Key};
use libos::fs;
use libos::stdio::{Fd, fd};

use crate::{fail, usage};

const LIMIT: usize = 4 << 20;

struct Editor {
    path: String,
    lines: Vec<String>,
    /// Cursor: line, and position in characters within it.
    row: usize,
    col: usize,
    /// First line and first column on the screen.
    top: usize,
    left: usize,
    cols: usize,
    rows: usize,
    modified: bool,
    /// A message in the status line until the next key.
    message: String,
    quit_warned: bool,
    /// `Some(text)` while typing a search.
    finding: Option<String>,
    last_find: String,
}

/// Display width of a character: combining marks (Vietnamese tone marks typed separately) take
/// no column. Wide characters are counted as one (shortcut: CJK text will misalign; fine for
/// the scripts the first release targets).
fn width(c: char) -> usize {
    if ('\u{300}'..='\u{36f}').contains(&c) {
        0
    } else {
        1
    }
}

/// Byte index of character `col` in `s` (the end if `col` is past it).
fn byte_at(s: &str, col: usize) -> usize {
    s.char_indices().nth(col).map_or(s.len(), |(i, _)| i)
}

impl Editor {
    fn line_len(&self, row: usize) -> usize {
        self.lines[row].chars().count()
    }

    fn text_rows(&self) -> usize {
        self.rows - 1
    }

    fn insert(&mut self, c: char) {
        let at = byte_at(&self.lines[self.row], self.col);
        self.lines[self.row].insert(at, c);
        self.col += 1;
        self.modified = true;
    }

    fn newline(&mut self) {
        let at = byte_at(&self.lines[self.row], self.col);
        let rest = self.lines[self.row].split_off(at);
        self.lines.insert(self.row + 1, rest);
        self.row += 1;
        self.col = 0;
        self.modified = true;
    }

    fn backspace(&mut self) {
        if self.col > 0 {
            self.col -= 1;
            let at = byte_at(&self.lines[self.row], self.col);
            self.lines[self.row].remove(at);
            self.modified = true;
        } else if self.row > 0 {
            let line = self.lines.remove(self.row);
            self.row -= 1;
            self.col = self.line_len(self.row);
            self.lines[self.row].push_str(&line);
            self.modified = true;
        }
    }

    fn delete(&mut self) {
        if self.col < self.line_len(self.row) {
            let at = byte_at(&self.lines[self.row], self.col);
            self.lines[self.row].remove(at);
            self.modified = true;
        } else if self.row + 1 < self.lines.len() {
            let next = self.lines.remove(self.row + 1);
            self.lines[self.row].push_str(&next);
            self.modified = true;
        }
    }

    fn save(&mut self) {
        let mut text = String::new();
        for l in &self.lines {
            text.push_str(l);
            text.push('\n');
        }
        // A file that was one empty line stays empty.
        if self.lines.len() == 1 && self.lines[0].is_empty() {
            text.clear();
        }
        match fs::write(&self.path, text.as_bytes()) {
            Ok(()) => {
                self.modified = false;
                self.message = alloc::format!("Saved {} lines", self.lines.len());
            }
            Err(e) => self.message = alloc::format!("Cannot save: {}", crate::message(e)),
        }
    }

    /// Next occurrence of `needle` after the cursor, wrapping around.
    fn find(&mut self, needle: &str) {
        if needle.is_empty() {
            return;
        }
        let n = self.lines.len();
        for k in 0..=n {
            let row = (self.row + k) % n;
            let from = if k == 0 {
                byte_at(&self.lines[row], self.col + 1)
            } else {
                0
            };
            if let Some(i) = self.lines[row].get(from..).and_then(|s| s.find(needle)) {
                self.row = row;
                self.col = self.lines[row][..from + i].chars().count();
                return;
            }
        }
        self.message = alloc::format!("Not found: {needle}");
    }

    /// Handles a key; false to quit.
    fn key(&mut self, key: Key) -> bool {
        if let Some(text) = self.finding.as_mut() {
            match key {
                Key::Char(c) => text.push(c),
                Key::Backspace => {
                    text.pop();
                }
                Key::Enter => {
                    let t = self.finding.take().unwrap();
                    let t = if t.is_empty() {
                        self.last_find.clone()
                    } else {
                        t
                    };
                    self.find(&t);
                    self.last_find = t;
                }
                Key::Interrupt | Key::Ctrl('f') | Key::Ctrl('q') => self.finding = None,
                _ => {}
            }
            return true;
        }
        let quit_warned = core::mem::take(&mut self.quit_warned);
        self.message.clear();
        let len = self.line_len(self.row);
        match key {
            Key::Char(c) => self.insert(c),
            Key::Tab => (0..4).for_each(|_| self.insert(' ')),
            Key::Enter => self.newline(),
            Key::Backspace => self.backspace(),
            Key::Delete => self.delete(),
            Key::Left if self.col > 0 => self.col -= 1,
            Key::Left if self.row > 0 => {
                self.row -= 1;
                self.col = self.line_len(self.row);
            }
            Key::Right if self.col < len => self.col += 1,
            Key::Right if self.row + 1 < self.lines.len() => {
                self.row += 1;
                self.col = 0;
            }
            Key::Up => self.row = self.row.saturating_sub(1),
            Key::Down => self.row = (self.row + 1).min(self.lines.len() - 1),
            Key::PageUp => self.row = self.row.saturating_sub(self.text_rows()),
            Key::PageDown => self.row = (self.row + self.text_rows()).min(self.lines.len() - 1),
            Key::Home => self.col = 0,
            Key::End => self.col = len,
            Key::Ctrl('s') => self.save(),
            Key::Ctrl('f') => self.finding = Some(String::new()),
            Key::Ctrl('q') | Key::Interrupt => {
                if !self.modified || quit_warned {
                    return false;
                }
                self.quit_warned = true;
                self.message = "Unsaved changes: Ctrl+Q again to quit, Ctrl+S to save".into();
            }
            _ => {}
        }
        self.col = self.col.min(self.line_len(self.row));
        true
    }

    /// Scrolls so the cursor is visible, then draws the screen and the status line.
    fn draw(&mut self) {
        let text_rows = self.text_rows();
        if self.row < self.top {
            self.top = self.row;
        } else if self.row >= self.top + text_rows {
            self.top = self.row + 1 - text_rows;
        }
        let line = &self.lines[self.row];
        let cursor_x: usize = line.chars().take(self.col).map(width).sum();
        if cursor_x < self.left {
            self.left = cursor_x;
        } else if cursor_x >= self.left + self.cols {
            self.left = cursor_x + 1 - self.cols;
        }
        let mut s = String::with_capacity(self.rows * (self.cols + 8));
        s.push_str("\x1b[?25l\x1b[H");
        for r in 0..text_rows {
            if let Some(l) = self.lines.get(self.top + r) {
                let mut x = 0;
                for c in l.chars() {
                    let w = width(c);
                    if x >= self.left && x + w <= self.left + self.cols {
                        s.push(c);
                    } else if w == 0 && x > self.left && x <= self.left + self.cols {
                        s.push(c); // a mark on the last visible character
                    }
                    x += w;
                }
            } else {
                s.push('~');
            }
            s.push_str("\x1b[K\r\n");
        }
        let status = match &self.finding {
            Some(t) => alloc::format!(" Find: {t}"),
            None if !self.message.is_empty() => alloc::format!(" {}", self.message),
            None => alloc::format!(
                " {}{}  Ln {}, Col {}   ^S Save  ^Q Quit  ^F Find",
                self.path,
                if self.modified { " [modified]" } else { "" },
                self.row + 1,
                self.col + 1
            ),
        };
        let status: String = status.chars().take(self.cols).collect();
        s.push_str("\x1b[7m");
        s.push_str(&status);
        (status.chars().count()..self.cols).for_each(|_| s.push(' '));
        s.push_str("\x1b[0m");
        let (cy, cx) = match &self.finding {
            Some(t) => (self.rows, 7 + t.chars().count()),
            None => (self.row - self.top + 1, cursor_x - self.left + 1),
        };
        s.push_str(&alloc::format!("\x1b[{cy};{cx}H\x1b[?25h"));
        let _ = libos::write_stdout(s.as_bytes());
    }
}

pub fn run(args: &[&str]) -> i64 {
    let [path] = args else {
        return usage("edit <file>");
    };
    if fd(0) != Fd::Console || fd(1) != Fd::Console {
        libos::eprintln!("edit: needs the console (no redirection)");
        return 1;
    }
    let path = libos::absolute(path);
    let text = match fs::metadata(&path) {
        Ok(m) if m.is_dir() => return fail("edit", &path, libos::Error::IsDir),
        Ok(m) if m.size as usize > LIMIT => {
            libos::eprintln!("edit: {path}: larger than 4 MiB, the limit");
            return 1;
        }
        Ok(_) => match fs::read(&path) {
            Ok(t) => t,
            Err(e) => return fail("edit", &path, e),
        },
        Err(libos::Error::NotFound) => Vec::new(),
        Err(e) => return fail("edit", &path, e),
    };
    let text = String::from_utf8_lossy(&text);
    let mut lines: Vec<String> = text.split('\n').map(String::from).collect();
    if lines.len() > 1 && lines.last().is_some_and(String::is_empty) {
        lines.pop(); // the final newline
    }
    if libos::set_raw(true).is_err() {
        libos::eprintln!("edit: no console");
        return 1;
    }
    let (cols, rows) = libos::terminal_size();
    let mut ed = Editor {
        path,
        lines,
        row: 0,
        col: 0,
        top: 0,
        left: 0,
        cols: cols as usize,
        rows: rows as usize,
        modified: false,
        message: String::new(),
        quit_warned: false,
        finding: None,
        last_find: String::new(),
    };
    let mut decoder = Decoder::default();
    let mut buf = [0u8; 256];
    ed.draw();
    'run: while let Ok(n) = libos::read_stdin(&mut buf) {
        for &b in &buf[..n] {
            if let Some(k) = decoder.feed(b)
                && !ed.key(k)
            {
                break 'run;
            }
        }
        ed.draw();
    }
    let _ = libos::write_stdout(b"\x1b[2J\x1b[H");
    let _ = libos::set_raw(false);
    0
}
