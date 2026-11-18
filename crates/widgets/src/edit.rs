//! Text editing widgets: `TextInput` (one line) and `TextArea` (many lines).

use alloc::string::String;
use alloc::vec::Vec;

use crate::{CHAR_H, CHAR_W, Canvas, Input, Key, Rect, scroll_bar, theme};

/// A one-line text field.
#[derive(Clone, Debug, Default)]
pub struct TextInput {
    pub text: String,
    /// The cursor, in characters.
    pub cursor: usize,
}

fn byte_at(s: &str, chars: usize) -> usize {
    s.char_indices().nth(chars).map_or(s.len(), |(b, _)| b)
}

impl TextInput {
    pub fn new(text: &str) -> TextInput {
        TextInput {
            text: text.into(),
            cursor: text.chars().count(),
        }
    }

    pub fn insert(&mut self, s: &str) {
        for c in s.chars().filter(|c| !c.is_control()) {
            let at = byte_at(&self.text, self.cursor);
            self.text.insert(at, c);
            self.cursor += 1;
        }
    }

    /// Applies a key; whether it was Enter.
    pub fn key(&mut self, k: Key) -> bool {
        let n = self.text.chars().count();
        match k {
            Key::Char(c) => self.insert(c.encode_utf8(&mut [0; 4])),
            Key::Backspace if self.cursor > 0 => {
                self.cursor -= 1;
                let at = byte_at(&self.text, self.cursor);
                self.text.remove(at);
            }
            Key::Delete if self.cursor < n => {
                let at = byte_at(&self.text, self.cursor);
                self.text.remove(at);
            }
            Key::Left => self.cursor = self.cursor.saturating_sub(1),
            Key::Right => self.cursor = (self.cursor + 1).min(n),
            Key::Home => self.cursor = 0,
            Key::End => self.cursor = n,
            Key::Enter => return true,
            _ => {}
        }
        false
    }

    /// Draws the field; with the focus, takes the key. Whether Enter was pressed.
    pub fn show(&mut self, c: &mut Canvas, i: &Input, r: Rect, focused: bool) -> bool {
        let enter = focused && i.key.is_some_and(|k| self.key(k));
        if i.clicked(r) {
            let col = ((i.x - r.x - 6 + CHAR_W / 2) / CHAR_W).max(0) as usize;
            self.cursor = col.min(self.text.chars().count());
        }
        c.fill(r, theme::FIELD);
        c.frame(
            r,
            if focused {
                theme::ACCENT
            } else {
                theme::BORDER
            },
        );
        let room = ((r.w - 12) / CHAR_W).max(1) as usize;
        let first = self.cursor.saturating_sub(room);
        let shown: String = self.text.chars().skip(first).take(room).collect();
        let inner = Rect::new(r.x + 6, r.y, r.w - 12, r.h);
        c.text_in(inner, &shown, theme::TEXT);
        if focused {
            let x = inner.x + (self.cursor - first) as i32 * CHAR_W;
            c.fill(
                Rect::new(x, r.y + (r.h - CHAR_H) / 2, 2, CHAR_H),
                theme::TEXT,
            );
        }
        enter
    }
}

/// A position in a `TextArea`: line, character.
pub type Pos = (usize, usize);

/// A multi-line text editor: scrolling, a selection (dragged with the mouse), search.
#[derive(Clone, Debug)]
pub struct TextArea {
    pub lines: Vec<Vec<char>>,
    pub cursor: Pos,
    /// The other end of the selection, if any.
    pub anchor: Option<Pos>,
    /// First line shown.
    pub top: usize,
    /// Changed since `modified` was last cleared.
    pub modified: bool,
}

impl Default for TextArea {
    fn default() -> TextArea {
        TextArea::new("")
    }
}

impl TextArea {
    pub fn new(text: &str) -> TextArea {
        TextArea {
            lines: text.split('\n').map(|l| l.chars().collect()).collect(),
            cursor: (0, 0),
            anchor: None,
            top: 0,
            modified: false,
        }
    }

    pub fn text(&self) -> String {
        let mut s = String::new();
        for (i, l) in self.lines.iter().enumerate() {
            if i > 0 {
                s.push('\n');
            }
            s.extend(l.iter());
        }
        s
    }

    fn clamp(&self, (l, c): Pos) -> Pos {
        let l = l.min(self.lines.len() - 1);
        (l, c.min(self.lines[l].len()))
    }

    /// The selection, start before end.
    pub fn selection(&self) -> Option<(Pos, Pos)> {
        let a = self.anchor?;
        (a != self.cursor).then(|| {
            if a < self.cursor {
                (a, self.cursor)
            } else {
                (self.cursor, a)
            }
        })
    }

    pub fn selected_text(&self) -> String {
        let Some(((l0, c0), (l1, c1))) = self.selection() else {
            return String::new();
        };
        let mut s = String::new();
        for l in l0..=l1 {
            let line = &self.lines[l];
            let from = if l == l0 { c0 } else { 0 };
            let to = if l == l1 { c1 } else { line.len() };
            s.extend(line[from..to].iter());
            if l != l1 {
                s.push('\n');
            }
        }
        s
    }

    /// Removes the selection; whether there was one.
    pub fn delete_selection(&mut self) -> bool {
        let Some(((l0, c0), (l1, c1))) = self.selection() else {
            self.anchor = None;
            return false;
        };
        let tail: Vec<char> = self.lines[l1][c1..].to_vec();
        self.lines[l0].truncate(c0);
        self.lines[l0].extend(tail);
        self.lines.drain(l0 + 1..=l1);
        (self.cursor, self.anchor, self.modified) = ((l0, c0), None, true);
        true
    }

    /// Inserts text (which may hold newlines) at the cursor, replacing the selection.
    pub fn insert(&mut self, s: &str) {
        self.delete_selection();
        for ch in s.chars() {
            let (l, c) = self.cursor;
            match ch {
                '\n' => {
                    let rest = self.lines[l].split_off(c);
                    self.lines.insert(l + 1, rest);
                    self.cursor = (l + 1, 0);
                }
                '\r' => {}
                ch => {
                    self.lines[l].insert(c, ch);
                    self.cursor = (l, c + 1);
                }
            }
        }
        self.modified = true;
    }

    /// Selects the next `query` after the cursor (wrapping); whether it was found.
    pub fn find(&mut self, query: &str) -> bool {
        let q: Vec<char> = query.chars().collect();
        if q.is_empty() {
            return false;
        }
        let n = self.lines.len();
        let (l0, c0) = self.cursor;
        for k in 0..=n {
            let l = (l0 + k) % n;
            let line = &self.lines[l];
            let from = if k == 0 { c0 } else { 0 };
            if line.len() >= q.len()
                && let Some(c) =
                    (from..=line.len() - q.len()).find(|&c| line[c..c + q.len()] == q[..])
            {
                self.anchor = Some((l, c));
                self.cursor = (l, c + q.len());
                return true;
            }
        }
        false
    }

    /// Applies a key (editing and moving).
    pub fn key(&mut self, k: Key, page: usize) {
        let (l, c) = self.cursor;
        let moving = matches!(
            k,
            Key::Left
                | Key::Right
                | Key::Up
                | Key::Down
                | Key::Home
                | Key::End
                | Key::PageUp
                | Key::PageDown
        );
        if moving {
            self.anchor = None;
        }
        match k {
            Key::Char(ch) => self.insert(ch.encode_utf8(&mut [0; 4])),
            Key::Tab => self.insert("    "),
            Key::Enter => self.insert("\n"),
            Key::Backspace => {
                if !self.delete_selection() {
                    if c > 0 {
                        self.lines[l].remove(c - 1);
                        self.cursor = (l, c - 1);
                    } else if l > 0 {
                        let line = self.lines.remove(l);
                        self.cursor = (l - 1, self.lines[l - 1].len());
                        self.lines[l - 1].extend(line);
                    }
                    self.modified = true;
                }
            }
            Key::Delete => {
                if !self.delete_selection() {
                    if c < self.lines[l].len() {
                        self.lines[l].remove(c);
                    } else if l + 1 < self.lines.len() {
                        let next = self.lines.remove(l + 1);
                        self.lines[l].extend(next);
                    }
                    self.modified = true;
                }
            }
            Key::Left if c > 0 => self.cursor = (l, c - 1),
            Key::Left if l > 0 => self.cursor = (l - 1, self.lines[l - 1].len()),
            Key::Right if c < self.lines[l].len() => self.cursor = (l, c + 1),
            Key::Right if l + 1 < self.lines.len() => self.cursor = (l + 1, 0),
            Key::Up => self.cursor = self.clamp((l.saturating_sub(1), c)),
            Key::Down => self.cursor = self.clamp((l + 1, c)),
            Key::Home => self.cursor = (l, 0),
            Key::End => self.cursor = (l, self.lines[l].len()),
            Key::PageUp => self.cursor = self.clamp((l.saturating_sub(page), c)),
            Key::PageDown => self.cursor = self.clamp((l + page, c)),
            _ => {}
        }
    }

    /// Draws the text in `r` (scroll bar on the right); with the focus it takes the key; the
    /// mouse places the cursor and drags a selection, the wheel scrolls.
    pub fn show(&mut self, c: &mut Canvas, i: &Input, r: Rect, focused: bool) {
        let text = Rect::new(r.x, r.y, r.w - 12, r.h);
        let rows = ((text.h - 4) / CHAR_H).max(1) as usize;
        if let Some(k) = i.key.filter(|_| focused) {
            self.key(k, rows);
        }
        let at = |i: &Input| {
            let l = self.top + ((i.y - text.y - 2).max(0) / CHAR_H) as usize;
            let col = ((i.x - text.x - 4 + CHAR_W / 2).max(0) / CHAR_W) as usize;
            self.clamp((l, col))
        };
        if i.clicked(text) {
            self.cursor = at(i);
            self.anchor = Some(self.cursor);
        } else if i.buttons & 1 != 0
            && i.pressed == 0
            && self.anchor.is_some()
            && text.contains(i.x, i.y)
        {
            self.cursor = at(i);
        }
        if i.wheel != 0 && r.contains(i.x, i.y) {
            let step = 3 * i.wheel.unsigned_abs() as usize;
            self.top = if i.wheel > 0 {
                self.top.saturating_sub(step)
            } else {
                self.top + step
            };
            self.top = self.top.min(self.lines.len().saturating_sub(1));
        } else {
            // Keep the cursor in view.
            if self.cursor.0 < self.top {
                self.top = self.cursor.0;
            } else if self.cursor.0 >= self.top + rows {
                self.top = self.cursor.0 + 1 - rows;
            }
        }
        c.fill(r, theme::FIELD);
        c.frame(
            text,
            if focused {
                theme::ACCENT
            } else {
                theme::BORDER
            },
        );
        let sel = self.selection();
        c.clip(text.inset(1));
        let cols = ((text.w - 8) / CHAR_W).max(1) as usize;
        let left = self.cursor.1.saturating_sub(cols - 1);
        for (row, l) in (self.top..self.lines.len()).take(rows).enumerate() {
            let y = text.y + 2 + row as i32 * CHAR_H;
            if let Some(((l0, c0), (l1, c1))) = sel
                && (l0..=l1).contains(&l)
            {
                let from = if l == l0 { c0 } else { 0 };
                let to = if l == l1 { c1 } else { self.lines[l].len() + 1 };
                let x0 = text.x + 4 + (from.saturating_sub(left)) as i32 * CHAR_W;
                let w = (to.saturating_sub(left.max(from))) as i32 * CHAR_W;
                c.fill(Rect::new(x0, y, w, CHAR_H), theme::SELECTION);
            }
            let s: String = self.lines[l].iter().skip(left).take(cols + 1).collect();
            c.text(text.x + 4, y, &s, theme::TEXT);
        }
        if focused && (self.top..self.top + rows).contains(&self.cursor.0) {
            let y = text.y + 2 + (self.cursor.0 - self.top) as i32 * CHAR_H;
            let x = text.x + 4 + (self.cursor.1 - left) as i32 * CHAR_W;
            c.fill(Rect::new(x, y, 2, CHAR_H), theme::TEXT);
        }
        c.unclip();
        scroll_bar(
            c,
            Rect::new(r.x + r.w - 12, r.y, 12, r.h),
            self.lines.len(),
            rows,
            self.top,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_edits() {
        let mut t = TextInput::new("ab");
        t.key(Key::Left);
        t.key(Key::Char('x'));
        assert_eq!((t.text.as_str(), t.cursor), ("axb", 2));
        t.key(Key::Backspace);
        t.key(Key::End);
        t.key(Key::Char('ệ'));
        assert_eq!(t.text, "abệ");
        assert!(t.key(Key::Enter));
    }

    #[test]
    fn area_edits_and_selects() {
        let mut a = TextArea::new("xin chao\nban");
        a.key(Key::End, 10);
        a.key(Key::Enter, 10);
        a.insert("moi");
        assert_eq!(a.text(), "xin chao\nmoi\nban");
        a.cursor = (0, 4);
        a.anchor = Some((2, 1));
        assert_eq!(a.selected_text(), "chao\nmoi\nb");
        a.key(Key::Backspace, 10);
        assert_eq!(a.text(), "xin an");
        a.cursor = (0, 0);
        assert!(a.find("an"));
        assert_eq!((a.anchor, a.cursor), (Some((0, 4)), (0, 6)));
        a.key(Key::Home, 10);
        a.key(Key::Backspace, 10);
        assert!(a.modified);
    }
}
